param(
    [string]$OutputDirectory = (Join-Path $PSScriptRoot '..\dist')
)

$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$manifestPath = Join-Path $repoRoot 'slint-app\Cargo.toml'
$exePath = Join-Path $repoRoot 'slint-app\target\release\glaze-slint.exe'

$manifest = Get-Content -LiteralPath $manifestPath -Raw
$versionMatch = [regex]::Match($manifest, '(?m)^version\s*=\s*"(?<version>[^"]+)"')
if (-not $versionMatch.Success) {
    throw "无法从 Cargo.toml 读取版本号：$manifestPath"
}
$version = $versionMatch.Groups['version'].Value

if (-not (Test-Path -LiteralPath $exePath -PathType Leaf)) {
    throw "缺少 Release 可执行文件，请先运行 cargo build --release：$exePath"
}

$outputPath = [System.IO.Path]::GetFullPath($OutputDirectory)
$archiveName = "Glaze-v$version-windows-x64.zip"
$archivePath = Join-Path $outputPath $archiveName
$checksumPath = "$archivePath.sha256"
if ((Test-Path -LiteralPath $archivePath) -or (Test-Path -LiteralPath $checksumPath)) {
    throw "发布产物已存在，不覆盖旧文件：$archivePath"
}

New-Item -ItemType Directory -Path $outputPath -Force | Out-Null
# 暂存目录按仓库约定放 Temp/，不用系统 %TEMP%
$tempRoot = Join-Path $repoRoot 'Temp'
New-Item -ItemType Directory -Path $tempRoot -Force | Out-Null
$stagingPath = Join-Path $tempRoot "glaze-release-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Path $stagingPath | Out-Null
try {
    Copy-Item -LiteralPath $exePath -Destination (Join-Path $stagingPath 'Glaze.exe')
    Copy-Item -LiteralPath (Join-Path $repoRoot 'README.md') -Destination $stagingPath
    Copy-Item -LiteralPath (Join-Path $repoRoot 'PRIVACY.md') -Destination $stagingPath
    Copy-Item -LiteralPath (Join-Path $repoRoot 'LICENSE') -Destination $stagingPath

    Compress-Archive -Path (Join-Path $stagingPath '*') -DestinationPath $archivePath
    $hash = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $archiveName" | Set-Content -LiteralPath $checksumPath -Encoding ascii
    Write-Host "Created $archivePath"
    Write-Host "SHA256 $hash"
}
finally {
    Remove-Item -LiteralPath $stagingPath -Recurse -Force
}
