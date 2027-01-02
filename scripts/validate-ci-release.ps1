param(
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$ExpectedX64Sha256,
    [string]$Directory = (Join-Path $PSScriptRoot '..\dist')
)

$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$match = Select-String -LiteralPath (Join-Path $repoRoot 'slint-app\Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $match) { throw 'Cannot read package version' }
$version = $match.Matches[0].Groups[1].Value
if ($env:GITHUB_REF_TYPE -eq 'tag' -and $env:GITHUB_REF_NAME -cne "v$version") {
    throw 'Release tag does not match package version'
}

$machines = @{ x64 = 0x8664; x86 = 0x014c; arm64 = 0xaa64 }
$expectedFiles = @()
$expectedEntries = @('Glaze.exe', 'README.md', 'PRIVACY.md', 'LICENSE')

foreach ($arch in @('x64', 'x86', 'arm64')) {
    $name = "Glaze-v$version-windows-$arch.zip"
    $expectedFiles += $name, "$name.sha256"
    $zip = Join-Path $Directory $name
    $checksum = Join-Path $Directory "$name.sha256"
    if (!(Test-Path -LiteralPath $zip -PathType Leaf) -or !(Test-Path -LiteralPath $checksum -PathType Leaf)) {
        throw "Missing package: $name"
    }
    $actual = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    if ((Get-Content -LiteralPath $checksum -Raw).Trim() -cne "$actual  $name") {
        throw "Checksum mismatch: $name"
    }

    # Verify the final ZIP contents (not an adjacent staging executable).
    $archive = [System.IO.Compression.ZipFile]::OpenRead($zip)
    try {
        $entries = @($archive.Entries | ForEach-Object FullName)
        if ($entries.Count -ne $expectedEntries.Count -or @(Compare-Object $expectedEntries $entries -CaseSensitive).Count -ne 0) {
            throw "Unexpected ZIP entries: $name"
        }
        $entry = $archive.GetEntry('Glaze.exe')
        if ($entry.Length -lt 70) { throw "Invalid executable: $name" }
        $stream = $entry.Open()
        $reader = [IO.BinaryReader]::new($stream)
        try {
            $header = $reader.ReadBytes(64)
            if ($header.Length -ne 64 -or $header[0] -ne 0x4d -or $header[1] -ne 0x5a) {
                throw "Missing DOS header: $name"
            }
            $offset = [BitConverter]::ToInt32($header, 60)
            if ($offset -lt 64 -or $offset -gt 65536 -or $offset + 6 -gt $entry.Length) {
                throw "Invalid PE header offset: $name"
            }
            if ($reader.ReadBytes($offset - 64).Length -ne $offset - 64 -or $reader.ReadUInt32() -ne 0x00004550) {
                throw "Missing PE signature: $name"
            }
            $machine = $reader.ReadUInt16()
            if ($machine -ne $machines[$arch]) {
                throw "Executable architecture mismatch: $name"
            }
        }
        finally {
            $reader.Dispose()
        }
        if ($arch -eq 'x64') {
            $stream = $entry.Open()
            try {
                $exeSha = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash.ToLowerInvariant()
                if ($exeSha -cne $ExpectedX64Sha256.ToLowerInvariant()) {
                    throw 'x64 packaged executable differs from verified build'
                }
            }
            finally { $stream.Dispose() }
        }
    }
    finally { $archive.Dispose() }
    Write-Host "Validated $name ($arch)"
}

$files = @(Get-ChildItem -LiteralPath $Directory -File | Select-Object -ExpandProperty Name)
if ($files.Count -ne $expectedFiles.Count -or @(Compare-Object $expectedFiles $files -CaseSensitive).Count -ne 0) {
    throw 'Unexpected release artifact set'
}
