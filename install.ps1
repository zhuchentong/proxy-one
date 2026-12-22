<#
.SYNOPSIS
  proxyone Windows x64 安装 / 卸载脚本（用户级，无需管理员权限）。

.DESCRIPTION
  - 从 GitHub Releases latest 直链下载 proxyone.exe 与 proxyone-nmh.exe（插件支持组件），
    逐个校验 .sha256 后安装到用户目录；
  - 写入 Chrome Native Messaging Host 注册表项（HKCU，32/64 位 Chrome 共用，无需管理员）；
  - 创建开始菜单快捷方式；
  - 可选写入开机启动项（与桌面端「设置 → 开机启动」写的是同一个 HKCU Run 值）；
  - 重复运行幂等；安装前会停止从本安装目录运行的 proxyone 进程（Windows 不允许覆盖运行中的 exe），
    后台服务下次启动会自愈恢复系统代理快照。

.PARAMETER InstallDir
  安装目录，默认 %LOCALAPPDATA%\Programs\proxyone。

.PARAMETER DownloadBase
  覆盖下载基地址（测试 / 镜像用），默认 GitHub latest release 直链。

.PARAMETER NoBrowser
  跳过插件支持组件 proxyone-nmh.exe 与 Chrome Host 注册表项。

.PARAMETER Autostart
  同时写入开机启动项（默认不改；桌面端设置页也可随时开关）。

.PARAMETER Uninstall
  卸载：删除安装目录、Chrome Host 注册表项、快捷方式与开机启动项。

.PARAMETER Purge
  配合 -Uninstall：同时删除用户数据目录 %LOCALAPPDATA%\proxyone（配置库与日志）。

.PARAMETER Help
  显示本帮助。

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File install.ps1
  powershell -ExecutionPolicy Bypass -File install.ps1 -InstallDir D:\Tools\proxyone
  powershell -ExecutionPolicy Bypass -File install.ps1 -Uninstall
  powershell -ExecutionPolicy Bypass -File install.ps1 -Uninstall -Purge
#>
[CmdletBinding()]
param(
    [string]$InstallDir = '',
    [string]$DownloadBase = '',
    [switch]$NoBrowser,
    [switch]$Autostart,
    [switch]$Uninstall,
    [switch]$Purge,
    [switch]$Help
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$Repo = 'zhuchentong/proxy-one'
$HostName = 'com.zhuchentong.proxyone'
$RegKey = "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$HostName"
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$RunValueName = 'proxyone'

function Log($msg)  { Write-Host "==> $msg" }
function Warn($msg) { Write-Host "警告: $msg" -ForegroundColor Yellow }
function Die($msg)  { Write-Host "错误: $msg" -ForegroundColor Red; exit 1 }

function Show-Help {
    Get-Content -Path $PSCommandPath -TotalCount 40 | ForEach-Object { $_ -replace '^<#?/?', '' -replace '^\.SYOPSIS', '用法:' }
    exit 0
}

if ($Help) { Show-Help }

# ---------------------------------------------------------------- 平台检查
if ($env:OS -ne 'Windows_NT') { Die '仅支持 Windows' }
if ([Environment]::Is64BitOperatingSystem -ne $true) { Die '仅支持 x64 Windows' }
if (-not $InstallDir) {
    $local = $env:LOCALAPPDATA
    if (-not $local) { Die '无法确定 %LOCALAPPDATA%，请用 -InstallDir 指定安装目录' }
    $InstallDir = Join-Path $local 'Programs\proxyone'
}
if (-not $DownloadBase) { $DownloadBase = "https://github.com/$Repo/releases/latest/download" }
$InstallDir = [IO.Path]::GetFullPath($InstallDir)
$Exe = Join-Path $InstallDir 'proxyone.exe'
$Nmh = Join-Path $InstallDir 'proxyone-nmh.exe'
$ManifestPath = Join-Path $InstallDir "$HostName.json"
$ShortcutPath = Join-Path ([Environment]::GetFolderPath('Programs')) 'proxyone.lnk'
$DataDir = if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'proxyone' } else { '' }

# ---------------------------------------------------------------- 进程管理
function Stop-InstalledProcesses {
    $targets = @($Exe, $Nmh)
    $procs = @(Get-Process -Name 'proxyone', 'proxyone-nmh' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and ($targets -contains $_.Path) })
    if ($procs.Count -eq 0) { return }
    Warn ("以下进程正在从安装目录运行，将被停止（后台服务下次启动会自动恢复系统代理）: " + (($procs | ForEach-Object { "$($_.ProcessName)#$($_.Id)" }) -join ', '))
    foreach ($p in $procs) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    $deadline = (Get-Date).AddSeconds(5)
    while ((Get-Date) -lt $deadline) {
        $left = @(Get-Process -Name 'proxyone', 'proxyone-nmh' -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -and ($targets -contains $_.Path) })
        if ($left.Count -eq 0) { return }
        Start-Sleep -Milliseconds 200
    }
    Die "无法停止正在运行的 proxyone 进程，请先从托盘退出后重试"
}

function Get-RunAutostart {
    try {
        $v = Get-ItemProperty -Path $RunKey -Name $RunValueName -ErrorAction SilentlyContinue
        if ($v) { return [string]$v.$RunValueName }
    } catch { }
    return ''
}

function Remove-RunAutostart {
    try {
        $v = Get-ItemProperty -Path $RunKey -Name $RunValueName -ErrorAction SilentlyContinue
        if (-not $v) { return }
        $cur = [string]$v.$RunValueName
        # 只移除指向被卸载目录（或目标已不存在）的启动项；其他安装位置的启动项不动。
        $target = ($cur -replace '^\s*"([^"]+)".*$', '$1').Trim()
        $pointsHere = $cur.IndexOf($InstallDir, [StringComparison]::OrdinalIgnoreCase) -ge 0
        if ($pointsHere -or -not (Test-Path $target)) {
            Remove-ItemProperty -Path $RunKey -Name $RunValueName -ErrorAction Stop
            Log '已移除开机启动项'
        } else {
            Warn "开机启动项指向其他安装位置（$cur），未改动"
        }
    } catch { Warn "移除开机启动项失败: $_" }
}

# ---------------------------------------------------------------- 卸载
if ($Uninstall) {
    Stop-InstalledProcesses
    Remove-RunAutostart
    if (Test-Path $RegKey) {
        try { Remove-Item -Path $RegKey -Recurse -Force -ErrorAction Stop; Log "已删除 Chrome Host 注册表项: $RegKey" }
        catch { Warn "删除注册表项失败: $_" }
    }
    if (Test-Path $ShortcutPath) { Remove-Item $ShortcutPath -Force -ErrorAction SilentlyContinue; Log "已删除快捷方式: $ShortcutPath" }
    if (Test-Path $InstallDir) { Remove-Item $InstallDir -Recurse -Force -ErrorAction SilentlyContinue; Log "已删除安装目录: $InstallDir" }
    if ($Purge) {
        if ($DataDir -and (Test-Path $DataDir)) { Remove-Item $DataDir -Recurse -Force -ErrorAction SilentlyContinue; Log "已删除用户数据目录: $DataDir" }
    } elseif ($DataDir -and (Test-Path $DataDir)) {
        Log "已保留用户数据目录（配置库与日志）: $DataDir（加 -Purge 可一并删除）"
    }
    Log '卸载完成'
    exit 0
}

# ---------------------------------------------------------------- 下载与校验
function Fetch($url, $out) {
    try {
        Invoke-WebRequest -Uri $url -OutFile $out -UseBasicParsing -Headers @{ 'User-Agent' = 'proxyone-install' }
    } catch {
        Die "下载失败: $url（网络受限时可设置 HTTPS_PROXY 环境变量后重试）: $_"
    }
}

function Assert-Sha256($file, $shaFile, $label) {
    $line = (Get-Content $shaFile -Raw).Trim()
    $expected = ($line -split '\s+')[0].ToLowerInvariant()
    if ($expected -notmatch '^[0-9a-f]{64}$') { Die "sha256 文件格式异常: $shaFile" }
    $actual = (Get-FileHash -Path $file -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) { Die "sha256 校验失败：$label 下载内容不完整或被篡改，已中止安装" }
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("proxyone-install." + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    # PowerShell 5.1 默认可能不启用 TLS 1.2
    try { [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12 } catch { }

    $assets = @('proxyone.exe')
    if (-not $NoBrowser) { $assets += 'proxyone-nmh.exe' }
    foreach ($a in $assets) {
        Log "下载 $a（$DownloadBase）"
        Fetch "$DownloadBase/$a" (Join-Path $tmp $a)
        Fetch "$DownloadBase/$a.sha256" (Join-Path $tmp "$a.sha256")
        Log "校验 $a sha256"
        Assert-Sha256 (Join-Path $tmp $a) (Join-Path $tmp "$a.sha256") $a
    }

    Stop-InstalledProcesses
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    foreach ($a in $assets) {
        Copy-Item (Join-Path $tmp $a) (Join-Path $InstallDir $a) -Force
    }
    Log "已安装: $($assets | ForEach-Object { Join-Path $InstallDir $_ })"
}
finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}

# ---------------------------------------------------------------- Chrome 插件支持组件
if ($NoBrowser) {
    Log '跳过插件支持组件与 Chrome Host 注册（-NoBrowser）'
}
elseif (-not (Test-Path $Nmh)) {
    Warn "未找到 $Nmh，跳过 Chrome Host 注册"
}
else {
    $manifestJson = & $Nmh --print-manifest $Nmh 2>$null
    if (-not $manifestJson) { Warn "生成 Chrome Host 清单失败（$Nmh --print-manifest）" }
    else {
        Set-Content -Path $ManifestPath -Value ($manifestJson -join "`n") -Encoding UTF8
        try {
            New-Item -Path $RegKey -Force | Out-Null
            Set-ItemProperty -Path $RegKey -Name '(default)' -Value $ManifestPath
            Log "已写入 Chrome Host 注册表项: $RegKey -> $ManifestPath"
        }
        catch { Warn "写入注册表项失败: $_（桌面端本身已正常安装，可稍后重新运行 install.ps1 重试）" }
    }
}

# ---------------------------------------------------------------- 快捷方式
try {
    $shell = New-Object -ComObject WScript.Shell
    $lnk = $shell.CreateShortcut($ShortcutPath)
    $lnk.TargetPath = $Exe
    $lnk.WorkingDirectory = $InstallDir
    $lnk.Description = 'proxyone · 代理故障切换网关'
    $lnk.Save()
    Log "已创建开始菜单快捷方式: $ShortcutPath"
}
catch { Warn "创建快捷方式失败: $_" }

# ---------------------------------------------------------------- 开机启动（可选）
if ($Autostart) {
    try {
        New-Item -Path $RunKey -Force | Out-Null
        Set-ItemProperty -Path $RunKey -Name $RunValueName -Value "`"$Exe`" --minimized"
        Log '已写入开机启动项（HKCU Run，登录后最小化启动到托盘）'
    }
    catch { Warn "写入开机启动项失败: $_" }
}
else {
    $cur = Get-RunAutostart
    if ($cur -and $cur -notlike "*$InstallDir*") {
        Warn "检测到开机启动项指向旧路径: $cur；将在桌面端重新开启「开机启动」时自动更新"
    }
}

# ---------------------------------------------------------------- 完成
Log "安装完成: $Exe"
Write-Host "启动界面: $Exe（GUI；首次启动会自动拉起每用户后台服务 proxyone.exe --daemon）"
Write-Host "后台服务: 由 GUI 自动启动/重连；退出 GUI 不影响后台代理"
if (-not $NoBrowser) { Write-Host "插件支持组件: $Nmh（Chrome 扩展需桌面端 v0.4.0 及以上）" }
Write-Host "卸载: powershell -ExecutionPolicy Bypass -File install.ps1 -Uninstall [-Purge]"
