[CmdletBinding()]
param([string]$OutputFile = (Join-Path ([Environment]::GetFolderPath('DesktopDirectory')) ("UU-Lite-诊断-" + (Get-Date -Format 'yyyyMMdd-HHmmss') + '.txt')))
# Read-only checks, no elevation, remote access, setup, or upload.
$ErrorActionPreference = 'Stop'
$report = New-Object 'System.Collections.Generic.List[string]'
function Add-DiagnosticLine([string]$Value) { $report.Add($Value) }
function Get-DiagnosticRows([string]$Path) {
    if (!(Test-Path -LiteralPath $Path)) { Add-DiagnosticLine "未找到日志"; return }
    $file = Get-Item -LiteralPath $Path
    Add-DiagnosticLine ("日志最后修改 " + $file.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss'))
    $events = New-Object 'System.Collections.Generic.List[string]'
    $timeouts = 0
    $categories = [ordered]@{
        'viewer startup [a-z_-]+'='启动'
        'GPU D3D11 SwapChain presenter active'='D3D11 呈现器就绪'
        'D3D11 presenter unavailable'='D3D11 初始化失败'
        'D3D11 (GPU )?present error'='GPU 呈现失败'
        'connected over QUIC'='QUIC 已连接'
        'welcome from'='握手成功'
        'viewer session ended'='查看会话结束'
        'viewer watchdog|viewer: no incoming QUIC'='连接停滞'
        'viewer stall diag'='画面停滞'
        'first_frame_timeout'='首帧超时'
        'capture-agent pipeline active'='采集启动'
        'switched codec pref'='切换编码'
        'zero-copy \w+ unavailable'='零拷贝编码失败'
        'hardware fallback \w+ unavailable'='备用硬编失败'
        'no hardware GPU encoder'='未能启用硬编'
        'H\.264 MFT probe failed'='H.264 编码器探测失败'
        'session-1 agent Ready failed'='被控采集启动失败'
        'hardware \w+ MFT stalled'='硬编停止出帧'
        'peer video stats'='对端反馈'
        'host video stats'='发送统计'
        'viewer stats:'='接收统计'
    }
    $sample = @{}
    foreach ($line in (Get-Content -LiteralPath $Path -Encoding UTF8 -Tail 15000)) {
        if ($line -notmatch '^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)') { continue }
        $ts = ([datetimeoffset]::Parse($Matches[1]+'Z')).LocalDateTime.ToString('MM-dd HH:mm:ss')
        if ($line -match 'ACK timeout') { $timeouts++; $lastAck = $ts; continue }
        foreach ($item in $categories.GetEnumerator()) {
            if ($line -notmatch $item.Key) { continue }
            $tag = $item.Value
            if ($tag -eq '启动') { $tag += ' ' + $Matches[0].Substring(15) }
            if ($tag -in @('发送统计','接收统计','对端反馈')) {
                $minute = $ts.Substring(0,11)
                if ($sample[$tag] -eq $minute -and $line -notmatch '(ack_wait_max=[6-9]\d\d|age=\d{4,})') { break }
                $sample[$tag] = $minute
            }
            # Export only allowlisted measurements. Never export raw lines, names, IPs or credentials.
            $data = [regex]::Matches($line, '(?i)\b(?:Nvenc|QuickSync|Amf|Lz4Fallback|MfSoftwareH264|TileJpeg|H264|Hevc|0x[0-9A-F]{8}|[0-9]{3,5}x[0-9]{3,5}|(?:rx|decoded_fps|pres|dec|rtt|ack_wait_max|lost_total|wire_bytes_total|age|up_loss|reverse_loss|decoded|presented|fps|eff_fps|live_kbps|rx_silent_ms)=[0-9.]+(?:ms|%)?)\b') | ForEach-Object { $_.Value }
            $events.Add("$ts $tag " + ($data -join ' '))
            break
        }
    }
    Add-DiagnosticLine "最近 15000 行内画面确认超时 $timeouts 次"
    if ($timeouts) { Add-DiagnosticLine "最后一次超时 $lastAck" }
    foreach ($row in ($events | Select-Object -Last 80)) { Add-DiagnosticLine $row }
}
Add-DiagnosticLine ('UU Lite 本机诊断  ' + (Get-Date -Format 'yyyy-MM-dd HH:mm:ss') + '  Windows ' + [Environment]::OSVersion.Version)
try {
    foreach ($gpu in (Get-CimInstance Win32_VideoController -OperationTimeoutSec 5)) {
        Add-DiagnosticLine ("显卡 {0}  驱动 {1}  设备状态码 {2}" -f $gpu.Name,$gpu.DriverVersion,$gpu.ConfigManagerErrorCode)
    }
} catch { Add-DiagnosticLine '显卡信息不可用' }
foreach ($proc in (Get-Process -Name uulite -ErrorAction SilentlyContinue)) {
    if (!$proc.MainWindowHandle.ToInt64()) { continue }
    $version = '未知'
    try { $version = $proc.MainModule.FileVersionInfo.ProductVersion } catch {}
    Add-DiagnosticLine ("前台进程版本 {0}  正在响应 {1}" -f $version,$proc.Responding)
}
try {
    $issues = Get-WinEvent -FilterHashtable @{LogName='Application'; Id=1000,1002; StartTime=(Get-Date).AddDays(-2)} -MaxEvents 120 -ErrorAction SilentlyContinue
    foreach ($event in $issues) {
        if ($event.Message -match '\b(uulite|msedgewebview2)\.exe\b') {
            Add-DiagnosticLine ("{0} Windows 事件 {1} {2}" -f $event.TimeCreated,$event.Id,$Matches[1])
        }
    }
} catch { Add-DiagnosticLine 'Windows 应用事件不可用' }
Add-DiagnosticLine "`n控制端"
Get-DiagnosticRows (Join-Path $env:LOCALAPPDATA 'UULite\uulite-client.log')
Add-DiagnosticLine "`n被控端"
Get-DiagnosticRows (Join-Path $env:ProgramData 'UULite\uulite.log')
$report | Out-File -LiteralPath $OutputFile -Encoding utf8 -NoClobber
Write-Host "已保存到 $OutputFile"
