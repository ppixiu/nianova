#Requires -Version 5.1
<#
.SYNOPSIS
    Build and package Nianlai (拈来) Windows release artifacts.
.DESCRIPTION
    Reads the workspace version from Cargo.toml, optionally runs workspace tests,
    builds release binaries, stages and packages portable and/or installed
    distributions, verifies the packed installer executable, and writes
    SHA256SUMS.txt.
.PARAMETER Target
    Release target to build: 'all' (default), 'installed', or 'portable'.
.PARAMETER Offline
    Pass --offline to Cargo invocations.
.PARAMETER SkipTests
    Skip running cargo test --workspace.
.PARAMETER OutDir
    Output directory for release artifacts. Relative paths resolve from the
    repository root.
#>
[CmdletBinding()]
param(
    [ValidateSet('all', 'installed', 'portable')]
    [string]$Target = 'all',

    [switch]$Offline,

    [switch]$SkipTests,

    [string]$OutDir = 'dist',

    [string]$MinCompatibleVersion = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

function Write-Utf8NoBom {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path,

        [Parameter(Mandatory = $true)]
        [string]$Content
    )

    $parent = [System.IO.Path]::GetDirectoryName($Path)
    if (-not [string]::IsNullOrEmpty($parent) -and -not (Test-Path -LiteralPath $parent -PathType Container)) {
        [System.IO.Directory]::CreateDirectory($parent) | Out-Null
    }
    [System.IO.File]::WriteAllText($Path, $Content, $script:Utf8NoBom)
}

function Assert-FileExists {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path,

        [Parameter(Mandatory = $true)]
        [string]$Label
    )

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Required $Label not found: $Path"
    }
}

function Reset-Directory {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path
    )

    if (Test-Path -LiteralPath $Path) {
        Remove-Item -LiteralPath $Path -Recurse -Force
    }
    [System.IO.Directory]::CreateDirectory($Path) | Out-Null
}

function Remove-FileIfExists {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path
    )

    if (Test-Path -LiteralPath $Path) {
        Remove-Item -LiteralPath $Path -Force
    }
}

function Get-WorkspaceVersion {
    param(
        [Parameter(Mandatory = $true)]
        [string]$CargoTomlPath
    )

    Assert-FileExists -Path $CargoTomlPath -Label 'Cargo.toml'

    $raw = [System.IO.File]::ReadAllText($CargoTomlPath, [System.Text.Encoding]::UTF8)
    $lines = $raw -split '\r?\n'
    $inWorkspacePackage = $false
    $foundSection = $false

    foreach ($line in $lines) {
        if ($line -match '^\s*\[workspace\.package\]\s*(?:#.*)?$') {
            $inWorkspacePackage = $true
            $foundSection = $true
            continue
        }
        if ($inWorkspacePackage -and $line -match '^\s*\[.+\]\s*(?:#.*)?$') {
            break
        }
        if ($inWorkspacePackage) {
            $match = [regex]::Match($line, '^\s*version\s*=\s*(?:"([^"]+)"|''([^'']+)'')\s*(?:#.*)?$')
            if ($match.Success) {
                $version = if ($match.Groups[1].Success) { $match.Groups[1].Value } else { $match.Groups[2].Value }
                if ([string]::IsNullOrWhiteSpace($version)) {
                    throw "Empty version in [workspace.package] in '$CargoTomlPath'."
                }
                if ($version -match '[\\/:*?"<>|\s]') {
                    throw "Invalid version string '$version' in [workspace.package] in '$CargoTomlPath'."
                }
                return $version
            }
        }
    }

    if (-not $foundSection) {
        throw "Section [workspace.package] not found in '$CargoTomlPath'."
    }
    throw "Key 'version = ""...""' not found under [workspace.package] in '$CargoTomlPath'."
}

function Invoke-External {
    param(
        [Parameter(Mandatory = $true)]
        [string]$FilePath,

        [Parameter(Mandatory = $true)]
        [string[]]$Arguments,

        [Parameter(Mandatory = $true)]
        [string]$Description,

        [switch]$WaitGui
    )

    Write-Host ""
    Write-Host ">>> $Description"
    Write-Host ("    " + $FilePath + " " + ($Arguments -join ' '))

    if ($WaitGui) {
        $quotedArgs = ($Arguments | ForEach-Object {
            if ($_ -match '[\s"]') {
                '"' + ($_ -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"'
            }
            else {
                $_
            }
        }) -join ' '
        $proc = Start-Process -FilePath $FilePath -ArgumentList $quotedArgs -Wait -PassThru -NoNewWindow
        $exitCode = $proc.ExitCode
    }
    else {
        $global:LASTEXITCODE = 0
        & $FilePath @Arguments
        $exitCode = $LASTEXITCODE
    }
    if ($exitCode -ne 0) {
        throw "$Description failed with exit code $exitCode."
    }
}

function New-PortableReadmeContent {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Version
    )

    $lines = @(
        "拈来 (Nianlai) v$Version 便携版使用说明",
        "========================================",
        "",
        "1. 启动方式",
        "   双击 nianlai-app.exe 即可启动程序。",
        "",
        "2. 数据存储",
        "   本便携版已包含 portable 标记文件，所有配置与数据均保存在当前目录下的",
        "   nianlai-data\ 文件夹中。请勿删除 portable 标记文件。",
        "",
        "3. 迁移与备份",
        "   移动、复制或备份整个文件夹即可完整保留所有配置、历史记录与数据。",
        "",
        "4. 索引服务说明",
        "   便携模式不会自动安装或注册提权的 nianlai-indexd Windows 索引服务。",
        "   若系统未安装该服务，程序会自动回退至目录索引模式运行。",
        "   nianlai-indexd.exe 仅在需要独立索引服务时使用。"
    )
    return ($lines -join "`r`n") + "`r`n"
}

function New-InstalledReadmeContent {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Version
    )

    $lines = @(
        "拈来 (Nianlai) v$Version 安装版使用说明",
        "========================================",
        "",
        "1. 程序组成",
        "   - nianlai-app.exe    ：主程序（普通权限，常驻系统托盘）",
        "   - nianlai-indexd.exe ：独立文件索引服务（可选提权运行）",
        "",
        "2. 数据存储",
        "   安装版用户数据默认保存在：%LOCALAPPDATA%\nookloom\nianlai",
        "   索引服务系统级数据保存在：%ProgramData%\nookloom\nianlai",
        "",
        "3. 卸载方式",
        "   可通过 Windows「设置 -> 应用」（已安装的应用）卸载，",
        "   或直接运行安装目录下的 uninstall.exe 执行卸载。"
    )
    return ($lines -join "`r`n") + "`r`n"
}

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    throw 'Parameter -OutDir cannot be empty.'
}

$repoRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$cargoTomlPath = Join-Path $repoRoot 'Cargo.toml'
$version = Get-WorkspaceVersion -CargoTomlPath $cargoTomlPath

if ([System.IO.Path]::IsPathRooted($OutDir)) {
    $outRoot = [System.IO.Path]::GetFullPath($OutDir)
}
else {
    $outRoot = [System.IO.Path]::GetFullPath((Join-Path $repoRoot $OutDir))
}

$outRootTrimmed = $outRoot.TrimEnd('\', '/')
$pathRoot = [System.IO.Path]::GetPathRoot($outRoot)
$pathRootTrimmed = if ($null -ne $pathRoot) { $pathRoot.TrimEnd('\', '/') } else { '' }
if ($outRootTrimmed.Equals($pathRootTrimmed, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing to use drive root as -OutDir: $outRoot"
}
if ($outRootTrimmed.Equals($repoRoot.TrimEnd('\', '/'), [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing to use repository root as -OutDir: $outRoot"
}

$buildPortable = $Target -in @('all', 'portable')
$buildInstalled = $Target -in @('all', 'installed')
$targetRoot = if ([string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
    Join-Path $repoRoot 'target'
} elseif ([System.IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
    [System.IO.Path]::GetFullPath($env:CARGO_TARGET_DIR)
} else {
    [System.IO.Path]::GetFullPath((Join-Path $repoRoot $env:CARGO_TARGET_DIR))
}
$releaseDir = Join-Path $targetRoot 'release'
$stagingRoot = Join-Path $outRoot '_staging'
$artifacts = @()

Write-Host "Nianlai Windows Release Build"
Write-Host "  Repo Root : $repoRoot"
Write-Host "  Version   : $version"
Write-Host "  Target    : $Target"
Write-Host "  Offline   : $([bool]$Offline)"
Write-Host "  SkipTests : $([bool]$SkipTests)"
Write-Host "  OutDir    : $outRoot"

$null = Get-Command -Name 'cargo' -ErrorAction Stop

$pushedLocation = $false
try {
    Push-Location -LiteralPath $repoRoot
    $pushedLocation = $true

    if (-not $SkipTests) {
        $testArgs = @('test', '--workspace', '--locked')
        if ($Offline) {
            $testArgs += '--offline'
        }
        Invoke-External -FilePath 'cargo' -Arguments $testArgs -Description 'Running workspace tests'
    }
    else {
        Write-Host ""
        Write-Host '>>> Skipping workspace tests (-SkipTests).'
    }

    $buildArgs = @('build', '--release', '--locked', '-p', 'nianlai-app', '-p', 'nianlai-indexd')
    if ($buildInstalled) {
        $buildArgs += @('-p', 'nianlai-installer')
    }
    if ($Offline) {
        $buildArgs += '--offline'
    }
    Invoke-External -FilePath 'cargo' -Arguments $buildArgs -Description 'Building release binaries'

    $appExe = Join-Path $releaseDir 'nianlai-app.exe'
    $indexdExe = Join-Path $releaseDir 'nianlai-indexd.exe'
    Assert-FileExists -Path $appExe -Label 'release binary nianlai-app.exe'
    Assert-FileExists -Path $indexdExe -Label 'release binary nianlai-indexd.exe'

    $installerExe = Join-Path $releaseDir 'nianlai-installer.exe'
    if ($buildInstalled) {
        Assert-FileExists -Path $installerExe -Label 'release binary nianlai-installer.exe'
    }

    if (-not (Test-Path -LiteralPath $outRoot -PathType Container)) {
        [System.IO.Directory]::CreateDirectory($outRoot) | Out-Null
    }
    Reset-Directory -Path $stagingRoot

    $checksumPath = Join-Path $outRoot 'SHA256SUMS.txt'
    Remove-FileIfExists -Path $checksumPath

    if ($buildPortable) {
        $portableName = "nianlai-$version-x64-portable"
        $portableDir = Join-Path $outRoot $portableName
        $portableZip = Join-Path $outRoot "$portableName.zip"

        Write-Host ""
        Write-Host ">>> Staging Portable Edition: $portableDir"
        Reset-Directory -Path $portableDir

        Copy-Item -LiteralPath $appExe -Destination (Join-Path $portableDir 'nianlai-app.exe') -Force
        Copy-Item -LiteralPath $indexdExe -Destination (Join-Path $portableDir 'nianlai-indexd.exe') -Force

        $portableMarker = Join-Path $portableDir 'portable'
        [System.IO.File]::WriteAllBytes($portableMarker, [byte[]]@())

        $portableReadme = Join-Path $portableDir 'README.txt'
        Write-Utf8NoBom -Path $portableReadme -Content (New-PortableReadmeContent -Version $version)

        Remove-FileIfExists -Path $portableZip
        Write-Host ">>> Compressing Portable Edition: $portableZip"
        Compress-Archive -LiteralPath $portableDir -DestinationPath $portableZip -Force
        Assert-FileExists -Path $portableZip -Label 'portable archive'
        $artifacts += $portableZip
    }

    if ($buildInstalled) {
        $installedStagingDir = Join-Path $stagingRoot 'installed'
        $setupExe = Join-Path $outRoot "nianlai-$version-x64-setup.exe"

        Write-Host ""
        Write-Host ">>> Staging Installed Edition: $installedStagingDir"
        Reset-Directory -Path $installedStagingDir

        Copy-Item -LiteralPath $appExe -Destination (Join-Path $installedStagingDir 'nianlai-app.exe') -Force
        Copy-Item -LiteralPath $indexdExe -Destination (Join-Path $installedStagingDir 'nianlai-indexd.exe') -Force

        $installedReadme = Join-Path $installedStagingDir 'README.txt'
        Write-Utf8NoBom -Path $installedReadme -Content (New-InstalledReadmeContent -Version $version)

        Remove-FileIfExists -Path $setupExe

        $packArgs = @(
            '--pack',
            '--input-dir', $installedStagingDir,
            '--out', $setupExe,
            '--version', $version
        )
        if (-not [string]::IsNullOrWhiteSpace($MinCompatibleVersion)) {
            $packArgs += @('--min-compatible-version', $MinCompatibleVersion.Trim())
        }
        Invoke-External -FilePath $installerExe -Arguments $packArgs -Description 'Packing self-contained installer' -WaitGui
        Assert-FileExists -Path $setupExe -Label 'packed installer executable'

        $verifyArgs = @(
            '--verify',
            '--package', $setupExe
        )
        Invoke-External -FilePath $setupExe -Arguments $verifyArgs -Description 'Verifying packed installer' -WaitGui
        $artifacts += $setupExe
    }

    if (@($artifacts).Count -eq 0) {
        throw 'No release artifacts were produced.'
    }

    $checksumLines = @()
    $summaryRows = @()
    foreach ($artifactPath in $artifacts) {
        $item = Get-Item -LiteralPath $artifactPath
        $hash = (Get-FileHash -LiteralPath $artifactPath -Algorithm SHA256).Hash.ToLowerInvariant()
        $sizeMb = [Math]::Round(($item.Length / 1MB), 2).ToString('F2', [System.Globalization.CultureInfo]::InvariantCulture)

        $checksumLines += "$hash  $($item.Name)"
        $summaryRows += [PSCustomObject]@{
            File        = $item.Name
            'Size (MB)' = $sizeMb
            SHA256      = $hash
        }
    }

    $checksumContent = ($checksumLines -join "`n") + "`n"
    Write-Utf8NoBom -Path $checksumPath -Content $checksumContent

    Write-Host ""
    Write-Host ">>> Release artifacts generated successfully (v$version):"
    $tableOutput = ($summaryRows | Format-Table -AutoSize | Out-String).TrimEnd()
    Write-Host $tableOutput
    Write-Host ""
    Write-Host "Checksums written to: $checksumPath"
}
finally {
    if (Test-Path -LiteralPath $stagingRoot) {
        try {
            Remove-Item -LiteralPath $stagingRoot -Recurse -Force
        }
        catch {
            Write-Warning "Failed to remove staging directory '$stagingRoot': $($_.Exception.Message)"
        }
    }
    if ($pushedLocation) {
        Pop-Location
    }
}
