# Green Dragon - ponte de sensores (streamer).
# Hospeda a LibreHardwareMonitorLib (open-source, MPL-2.0) e emite um snapshot
# JSON compacto por linha a cada ~1s. Codigo de integracao proprio do Green Dragon.
param([int]$ParentPid = 0)
$ErrorActionPreference = 'Stop'
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch {}
$libDir = Split-Path -Parent $MyInvocation.MyCommand.Definition

[System.AppDomain]::CurrentDomain.add_AssemblyResolve({
  param($s, $e)
  $nm = ($e.Name -split ',')[0]
  $p  = Join-Path $libDir ($nm + '.dll')
  if (Test-Path $p) { return [System.Reflection.Assembly]::LoadFrom($p) }
  return $null
})
[System.Reflection.Assembly]::LoadFrom((Join-Path $libDir 'LibreHardwareMonitorLib.dll')) | Out-Null

$c = New-Object LibreHardwareMonitor.Hardware.Computer
$c.IsCpuEnabled         = $true
$c.IsGpuEnabled         = $true
$c.IsMotherboardEnabled = $true
$c.IsMemoryEnabled      = $true
$c.IsStorageEnabled     = $true
$c.IsControllerEnabled  = $true
$c.IsNetworkEnabled     = $true
try { $c.IsBatteryEnabled = $true } catch {}
$c.Open()
Start-Sleep -Milliseconds 400

function Snap($hw) {
  $hw.Update()
  $ss = New-Object System.Collections.ArrayList
  foreach ($s in $hw.Sensors) {
    $v = $s.Value
    if ($null -ne $v) { $v = [math]::Round([double]$v, 2) }
    [void]$ss.Add(@($s.Name, "$($s.SensorType)", $v))
  }
  $sub = New-Object System.Collections.ArrayList
  foreach ($h in $hw.SubHardware) { [void]$sub.Add((Snap $h)) }
  return @{ n = $hw.Name; t = "$($hw.HardwareType)"; s = $ss.ToArray(); sub = $sub.ToArray() }
}

Write-Output "READY"
[Console]::Out.Flush()
while ($true) {
  if ($ParentPid -gt 0) {
    if (-not (Get-Process -Id $ParentPid -ErrorAction SilentlyContinue)) { break }
  }
  try {
    $arr = New-Object System.Collections.ArrayList
    foreach ($hw in $c.Hardware) { [void]$arr.Add((Snap $hw)) }
    $json = ConvertTo-Json -InputObject ([object[]]$arr.ToArray()) -Depth 8 -Compress
    [Console]::Out.WriteLine($json)
    [Console]::Out.Flush()
  } catch {
    [Console]::Out.WriteLine('{"err":"' + ($_.Exception.Message -replace '"','') + '"}')
    [Console]::Out.Flush()
  }
  Start-Sleep -Milliseconds 1000
}
try { $c.Close() } catch {}
