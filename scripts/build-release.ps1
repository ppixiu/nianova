#Requires -Version 5.1
<#
.SYNOPSIS
    Build and package Nianova Windows release artifacts.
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

    [string]$MinCompatibleVersion = '',

    [switch]$EmitManifest,

    [string]$ReleaseNotesPath = '',

    [string]$ReleaseUrl = '',

    [switch]$Breaking,

    [string]$BreakingReason = ''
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
        "Nianova v$Version 便携版使用说明",
        "========================================",
        "",
        "1. 启动方式",
        "   双击 nianova-app.exe 即可启动程序。",
        "",
        "2. 数据存储",
        "   本便携版已包含 portable 标记文件，所有配置与数据均保存在当前目录下的",
        "   nianova-data\ 文件夹中。请勿删除 portable 标记文件。",
        "",
        "3. 迁移与备份",
        "   移动、复制或备份整个文件夹即可完整保留所有配置、历史记录与数据。",
        "",
        "4. 索引服务说明",
        "   便携模式不会自动安装或注册提权的 nianova-indexd Windows 索引服务。",
        "   若系统未安装该服务，程序会自动回退至目录索引模式运行。",
        "   nianova-indexd.exe 仅在需要独立索引服务时使用。"
    )
    return ($lines -join "`r`n") + "`r`n"
}

function New-InstalledReadmeContent {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Version
    )

    $lines = @(
        "Nianova v$Version 安装版使用说明",
        "========================================",
        "",
        "1. 程序组成",
        "   - nianova-app.exe    ：主程序（普通权限，常驻系统托盘）",
        "   - nianova-indexd.exe ：独立文件索引服务（可选提权运行）",
        "",
        "2. 数据存储",
        "   安装版用户数据默认保存在：%LOCALAPPDATA%\nookloom\nianova",
        "   索引服务系统级数据保存在：%ProgramData%\nookloom\nianova",
        "",
        "3. 卸载方式",
        "   可通过 Windows「设置 -> 应用」（已安装的应用）卸载，",
        "   或直接运行安装目录下的 uninstall.exe 执行卸载。"
    )
    return ($lines -join "`r`n") + "`r`n"
}

function Get-IpcProtocolVersion {
    param(
        [Parameter(Mandatory = $true)]
        [string]$FramingRsPath
    )

    Assert-FileExists -Path $FramingRsPath -Label 'nianova-ipc framing.rs'
    $raw = [System.IO.File]::ReadAllText($FramingRsPath, [System.Text.Encoding]::UTF8)
    $match = [regex]::Match($raw, 'pub\s+const\s+PROTOCOL_VERSION\s*:\s*u16\s*=\s*(\d+)\s*;')
    if (-not $match.Success) {
        throw "Could not parse PROTOCOL_VERSION from '$FramingRsPath'."
    }
    return [int]$match.Groups[1].Value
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

$releaseMetaPath = Join-Path $repoRoot 'release-meta.json'
$metaBreaking = $false
$metaBreakingReason = ''
$metaMinCompat = ''
$metaNotesMd = ''
if (Test-Path -LiteralPath $releaseMetaPath -PathType Leaf) {
    try {
        $metaObj = Get-Content -LiteralPath $releaseMetaPath -Raw -Encoding UTF8 | ConvertFrom-Json
        if ($metaObj -and "$($metaObj.version)".Trim() -eq $version) {
            $metaBreaking = [bool]$metaObj.breaking_update
            if ($null -ne $metaObj.breaking_reason) {
                $metaBreakingReason = "$($metaObj.breaking_reason)".Trim()
            }
            if ($null -ne $metaObj.min_compatible_version) {
                $metaMinCompat = "$($metaObj.min_compatible_version)".Trim()
            }
            if ($null -ne $metaObj.notes_md) {
                $metaNotesMd = "$($metaObj.notes_md)".Trim()
            }
        }
    }
    catch {
        Write-Warning "Failed to parse release-meta.json: $($_.Exception.Message)"
    }
}

$effectiveBreaking = ([bool]$Breaking) -or $metaBreaking
$effectiveBreakingReason = if (-not [string]::IsNullOrWhiteSpace($BreakingReason)) {
    $BreakingReason.Trim()
} else {
    $metaBreakingReason
}
$effectiveMinCompat = if (-not [string]::IsNullOrWhiteSpace($MinCompatibleVersion)) {
    $MinCompatibleVersion.Trim()
} elseif (-not [string]::IsNullOrWhiteSpace($metaMinCompat)) {
    $metaMinCompat
} elseif ($effectiveBreaking) {
    $version
} else {
    ''
}

Write-Host "Nianova Windows Release Build"
Write-Host "  Repo Root : $repoRoot"
Write-Host "  Version   : $version"
Write-Host "  Breaking  : $effectiveBreaking"
if (-not [string]::IsNullOrWhiteSpace($effectiveMinCompat)) {
    Write-Host "  MinCompat : $effectiveMinCompat"
}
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

    $buildArgs = @('build', '--release', '--locked', '-p', 'nianova-app', '-p', 'nianova-indexd')
    if ($buildInstalled) {
        $buildArgs += @('-p', 'nianova-installer')
    }
    if ($Offline) {
        $buildArgs += '--offline'
    }
    Invoke-External -FilePath 'cargo' -Arguments $buildArgs -Description 'Building release binaries'

    $appExe = Join-Path $releaseDir 'nianova-app.exe'
    $indexdExe = Join-Path $releaseDir 'nianova-indexd.exe'
    Assert-FileExists -Path $appExe -Label 'release binary nianova-app.exe'
    Assert-FileExists -Path $indexdExe -Label 'release binary nianova-indexd.exe'

    $installerExe = Join-Path $releaseDir 'nianova-installer.exe'
    if ($buildInstalled) {
        Assert-FileExists -Path $installerExe -Label 'release binary nianova-installer.exe'
    }

    if (-not (Test-Path -LiteralPath $outRoot -PathType Container)) {
        [System.IO.Directory]::CreateDirectory($outRoot) | Out-Null
    }
    Reset-Directory -Path $stagingRoot

    $checksumPath = Join-Path $outRoot 'SHA256SUMS.txt'
    Remove-FileIfExists -Path $checksumPath

    if ($buildPortable) {
        $portableName = "nianova-$version-x64-portable"
        $portableDir = Join-Path $outRoot $portableName
        $portableZip = Join-Path $outRoot "$portableName.zip"

        Write-Host ""
        Write-Host ">>> Staging Portable Edition: $portableDir"
        Reset-Directory -Path $portableDir

        Copy-Item -LiteralPath $appExe -Destination (Join-Path $portableDir 'nianova-app.exe') -Force
        Copy-Item -LiteralPath $indexdExe -Destination (Join-Path $portableDir 'nianova-indexd.exe') -Force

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
        $setupExe = Join-Path $outRoot "nianova-$version-x64-setup.exe"

        Write-Host ""
        Write-Host ">>> Staging Installed Edition: $installedStagingDir"
        Reset-Directory -Path $installedStagingDir

        Copy-Item -LiteralPath $appExe -Destination (Join-Path $installedStagingDir 'nianova-app.exe') -Force
        Copy-Item -LiteralPath $indexdExe -Destination (Join-Path $installedStagingDir 'nianova-indexd.exe') -Force

        $installedReadme = Join-Path $installedStagingDir 'README.txt'
        Write-Utf8NoBom -Path $installedReadme -Content (New-InstalledReadmeContent -Version $version)

        Remove-FileIfExists -Path $setupExe

        $packArgs = @(
            '--pack',
            '--input-dir', $installedStagingDir,
            '--out', $setupExe,
            '--version', $version
        )
        if (-not [string]::IsNullOrWhiteSpace($effectiveMinCompat)) {
            $packArgs += @('--min-compatible-version', $effectiveMinCompat)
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

    if ($EmitManifest) {
        if (-not ($buildInstalled -and $buildPortable)) {
            throw '-EmitManifest requires -Target all so both setup and portable artifacts exist.'
        }
        $framingPath = Join-Path $repoRoot 'crates\nianova-ipc\src\framing.rs'
        $ipcProtocol = Get-IpcProtocolVersion -FramingRsPath $framingPath
        $tag = "v$version"
        $resolvedReleaseUrl = if ([string]::IsNullOrWhiteSpace($ReleaseUrl)) {
            "https://github.com/ppixiu/nianova/releases/tag/$tag"
        } else {
            $ReleaseUrl.Trim()
        }
        $notesMd = ''
        if (-not [string]::IsNullOrWhiteSpace($ReleaseNotesPath)) {
            Assert-FileExists -Path $ReleaseNotesPath -Label 'release notes file'
            $notesMd = [System.IO.File]::ReadAllText($ReleaseNotesPath, [System.Text.Encoding]::UTF8).Trim()
        } elseif (-not [string]::IsNullOrWhiteSpace($metaNotesMd)) {
            $notesMd = $metaNotesMd
        }
        if ($effectiveBreaking -and ($notesMd -notmatch '破坏性更新')) {
            $reasonLine = if (-not [string]::IsNullOrWhiteSpace($effectiveBreakingReason)) {
                $effectiveBreakingReason
            } else {
                '此版本包含破坏性更新，升级时安装程序将默认勾选先卸载旧版本（可选保留个人数据）。'
            }
            $banner = "> [!WARNING]`n> **破坏性更新**：$reasonLine"
            $notesMd = if ([string]::IsNullOrWhiteSpace($notesMd)) { $banner } else { "$banner`n`n$notesMd" }
        }
        $setupItem = Get-Item -LiteralPath (Join-Path $outRoot "nianova-$version-x64-setup.exe")
        $portableItem = Get-Item -LiteralPath (Join-Path $outRoot "nianova-$version-x64-portable.zip")
        $setupSha = (Get-FileHash -LiteralPath $setupItem.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        $portableSha = (Get-FileHash -LiteralPath $portableItem.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        $minCompatValue = if ([string]::IsNullOrWhiteSpace($effectiveMinCompat)) { $null } else { $effectiveMinCompat }
        $breakingReasonValue = if ($effectiveBreaking -and -not [string]::IsNullOrWhiteSpace($effectiveBreakingReason)) { $effectiveBreakingReason } else { $null }
        $manifestObj = [ordered]@{
            schema_version         = 1
            version                = $version
            channel                = 'stable'
            pub_date               = [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ', [System.Globalization.CultureInfo]::InvariantCulture)
            min_compatible_version = $minCompatValue
            breaking_update        = [bool]$effectiveBreaking
            breaking_reason        = $breakingReasonValue
            ipc_protocol_version   = $ipcProtocol
            release_url            = $resolvedReleaseUrl
            notes_md               = $notesMd
            assets                 = [ordered]@{
                windows_x64_setup    = [ordered]@{
                    filename = $setupItem.Name
                    url      = "https://github.com/ppixiu/nianova/releases/download/$tag/$($setupItem.Name)"
                    size     = [int64]$setupItem.Length
                    sha256   = $setupSha
                }
                windows_x64_portable = [ordered]@{
                    filename = $portableItem.Name
                    url      = "https://github.com/ppixiu/nianova/releases/download/$tag/$($portableItem.Name)"
                    size     = [int64]$portableItem.Length
                    sha256   = $portableSha
                }
            }
        }
        $manifestPath = Join-Path $outRoot 'latest.json'
        $manifestJson = ($manifestObj | ConvertTo-Json -Depth 6) + "`n"
        Write-Utf8NoBom -Path $manifestPath -Content $manifestJson
        Write-Host "Update manifest written to: $manifestPath"
    }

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
