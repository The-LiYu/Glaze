# Glaze 本地回归：编译检查 + 单测。
# 提交前可用一条命令按 Windows CI 的参数运行 Clippy 和单元测试。
#
#   powershell -NoProfile -File scripts\check.ps1
#   powershell -NoProfile -File scripts\check.ps1 -Fmt      # 额外检查 rustfmt（全仓尚未统一格式，默认不查）
#
# clippy 带 -D warnings：任何告警都算失败。
# 退出码非 0 表示有一步没通过；每一步的完整输出都在控制台上。

param(
    [switch]$Fmt
)

$ErrorActionPreference = 'Stop'
$slintApp = Join-Path $PSScriptRoot '..\slint-app'
Push-Location $slintApp
try {
    if ($Fmt) {
        Write-Host '== cargo fmt --check ==' -ForegroundColor Cyan
        cargo fmt --check
        if ($LASTEXITCODE -ne 0) { throw 'rustfmt 不通过：先在 slint-app 目录跑 cargo fmt' }
    }

    Write-Host '== cargo clippy ==' -ForegroundColor Cyan
    # -D warnings：告警也当场算失败，避免又攒起来
    cargo clippy --locked --release --all-targets -- -D warnings
    if ($LASTEXITCODE -ne 0) { throw 'clippy 不通过（error / warning 都算），按提示修掉' }

    Write-Host '== cargo test ==' -ForegroundColor Cyan
    cargo test --locked --release -- --test-threads=1
    if ($LASTEXITCODE -ne 0) { throw '单元测试不通过' }

    Write-Host "`n全部通过。" -ForegroundColor Green
}
finally {
    Pop-Location
}
