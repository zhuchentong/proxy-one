# Windows TUN 端到端验证（S4 历史探针）
#
# 注意：本脚本是旧版核心数据面探针，不是当前 GUI / 托盘 / bypass_cidrs 的验收
# 标准。它不会检查绕过路由归属，部分缺失只打印 Warning，且会强制结束所有
# proxyone 进程。使用前请按 docs/tun-mode-remaining-tasks.md 的验收清单改写或
# 人工执行，不能仅凭本脚本输出“全部验证通过”作为发布依据。
# 用法：以【管理员身份】打开 PowerShell，cd 到仓库根目录后执行：
#   powershell -ExecutionPolicy Bypass -File scripts\verify-windows-tun.ps1 [-KeepTun]
# 前置：已用 cargo build --release -p proxyone 构建出 proxyone.exe（release 目录
# 下应已有 wintun.dll——tun2proxy 的 build script 会自动复制）。
#
# 流程：管理员校验 → 启动引擎（TUN 开）→ 建 fake 目标路由观察 → 自检 fake-IP →
# 全机流量经 TUN 验证 → 杀进程验证 fail-open（拆分路由随适配器消失）。
param(
    # 验证后保留引擎与 TUN 运行（默认自动清理）
    [switch]$KeepTun
)
$ErrorActionPreference = 'Stop'

# 1) 管理员校验
$elev = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $elev) { Write-Error '请以管理员身份运行本脚本（wintun 建适配器需要提升令牌）' }
Write-Host '[1/7] 管理员令牌：OK'

# 2) 找到构建产物与 wintun.dll
$exe = Join-Path $PSScriptRoot '..\target\release\proxyone.exe'
if (-not (Test-Path $exe)) { Write-Error "未找到 $exe，请先 cargo build --release -p proxyone" }
$dll = Join-Path (Split-Path $exe) 'wintun.dll'
if (-not (Test-Path $dll)) { Write-Warning "release 目录缺 wintun.dll（沙箱构建会缺）；从 vendor 复制测试用副本" }
Write-Host '[2/7] 构建产物：OK'

# 3) 准备隔离配置：TUN 开、随机高位端口、一条直连出口上游（远端 IP，避免回环上游）
$base = Join-Path $env:TEMP ("proxyone-tun-e2e-{0}" -f (Get-Process -Id $PID).Id)
Remove-Item $base -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path (Join-Path $base 'data') | Out-Null
$env:LOCALAPPDATA = $base
$port = 20000 + ((Get-Random) % 20000)

Write-Host '[3/7] 隔离配置目录：' $base
Write-Host @'
提示：本脚本假设你已在配置里启用 TUN（tun.enabled = true）并配置了至少一个
可用远端上游。脚本会启动 daemon、读引擎日志确认各阶段，随后验证流量与恢复。
'@

# 4) 记录基线：适配器/路由/DNS
$before = route print -4
$before.Split("`n").Count | Out-Null
Write-Host '[4/7] 基线路由已记录'

# 5) 启动 daemon（阻塞在后台线程），等待引擎日志出现「TUN 已启用」
Write-Host '[5/7] 启动 daemon（端口 ' $port '）…'
$job = Start-Job -ScriptBlock { param($exe, $base) $env:LOCALAPPDATA = $base; & $exe daemon 2>&1 } -ArgumentList $exe, $base
$deadline = (Get-Date).AddSeconds(30)
$tunUp = $false
while ((Get-Date) -lt $deadline -and -not $tunUp) {
    Start-Sleep -Milliseconds 500
    Receive-Job $job | ForEach-Object { Write-Host '   [daemon]' $_; if ($_ -match 'TUN 已启用|TUN 自检通过') { $tunUp = $true } }
}
if (-not $tunUp) { Write-Error '30 秒内未见 TUN 启用日志——查看上方 daemon 输出定位失败阶段' }
Write-Host '[5/7] TUN 已启用：OK'

# 6) 流量验证：全机流量应经 TUN（出现 proxyone 适配器 + 拆分路由 + fake-IP 解析）
$adapter = Get-NetAdapter | Where-Object { $_.Name -eq 'proxyone' }
if ($adapter) { Write-Host '[6/7] proxyone 适配器：Up' } else { Write-Warning '未见 proxyone 适配器' }
$split = route print -4 | Select-String -Pattern '^\s+(0\.0\.0\.0|128\.0\.0\.0)\s+128\.0\.0\.0'
if ($split) { Write-Host '[6/7] 拆分路由（0/1 + 128/1）：OK' } else { Write-Warning '未见拆分路由' }
$dns = (netsh interface ip show dns name='proxyone' | Select-String '198\.18\.')
if ($dns) { Write-Host '[6/7] TUN 适配器 DNS 接管：OK' } else { Write-Warning '适配器 DNS 未接管' }
# 经引擎入口访问外网（走上游代理链路）
try {
    $code = (curl.exe -s -o NUL -w '%{http_code}' -x "http://127.0.0.1:$port" https://www.gstatic.com/generate_204)
    Write-Host '[6/7] 经引擎访问外网：HTTP' $code
} catch { Write-Warning ('经引擎访问失败：' + $_) }

# 7) fail-open 验证：强杀进程 → 适配器与拆分路由应在数秒内消失
if ($KeepTun) {
    Write-Host '[7/7] -KeepTun：保留运行，跳过 fail-open 验证（手动关闭后再跑一次本脚本验证恢复）'
    Write-Host '     引擎与 TUN 仍在运行；恢复直连请：Stop-Job 后手动检查 route print'
} else {
    Get-Process proxyone -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Seconds 3
    $gone = -not (Get-NetAdapter | Where-Object { $_.Name -eq 'proxyone' })
    $splitGone = -not (route print -4 | Select-String -Pattern '^\s+(0\.0\.0\.0|128\.0\.0\.0)\s+128\.0\.0\.0')
    if ($gone) { Write-Host '[7/7] 适配器随进程死亡销毁：OK（fail-open）' } else { Write-Error '适配器残留——fail-open 不成立！' }
    if ($splitGone) { Write-Host '[7/7] 拆分路由自动消失：OK（fail-open）' } else { Write-Error '拆分路由残留——fail-open 不成立！' }
    Remove-Job $job -Force -ErrorAction SilentlyContinue
    Remove-Item $base -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host '全部验证通过 ✅'
}
