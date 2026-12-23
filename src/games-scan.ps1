# Green Dragon - varredura de jogos instalados (Steam + Epic, em todos os discos).
# Detecta nome, executavel principal e o estado atual da prioridade (IFEO).
$ErrorActionPreference = 'SilentlyContinue'
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch {}

$JUNK = 'UnityCrashHandler|crashpad|crashhandler|crashreport|vcredist|vc_redist|dxsetup|dxwebsetup|directx|redist|unins|^setup|installer|notification|helper|cefsub|easyanticheat|eac_|battleye|be_|activation|touchup|dotnet|oalinst|rendererhelper|zfgamebrowser|crashsender'
$IFEO = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options'

# Extracao do icone REAL do executavel (128px, PNG base64).
Add-Type -AssemblyName System.Drawing -ErrorAction SilentlyContinue
Add-Type -Namespace GD -Name IconX -MemberDefinition @'
[DllImport("user32.dll", CharSet=CharSet.Unicode)]
public static extern int PrivateExtractIcons(string f, int idx, int cx, int cy, IntPtr[] h, int[] id, int n, int flags);
[DllImport("user32.dll")] public static extern bool DestroyIcon(IntPtr h);
'@ -ErrorAction SilentlyContinue
function IconB64([string]$path){
  if(-not (Test-Path -LiteralPath $path)){ return $null }
  try {
    $h = New-Object IntPtr[] 1; $id = New-Object int[] 1
    $n = [GD.IconX]::PrivateExtractIcons($path, 0, 128, 128, $h, $id, 1, 0)
    if($n -gt 0 -and $h[0] -ne [IntPtr]::Zero){
      $ic = [System.Drawing.Icon]::FromHandle($h[0]); $bmp = $ic.ToBitmap()
      $ms = New-Object System.IO.MemoryStream; $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
      $b64 = [Convert]::ToBase64String($ms.ToArray())
      $bmp.Dispose(); $ic.Dispose(); $ms.Dispose(); [void][GD.IconX]::DestroyIcon($h[0])
      if($b64){ return $b64 }
    }
  } catch {}
  try {
    $ic = [System.Drawing.Icon]::ExtractAssociatedIcon($path)
    if($ic){ $bmp=$ic.ToBitmap(); $ms=New-Object System.IO.MemoryStream; $bmp.Save($ms,[System.Drawing.Imaging.ImageFormat]::Png); $b64=[Convert]::ToBase64String($ms.ToArray()); $bmp.Dispose();$ic.Dispose();$ms.Dispose(); return $b64 }
  } catch {}
  return $null
}

function Prio([string]$exe){
  $v = (Get-ItemProperty -Path (Join-Path (Join-Path $IFEO $exe) 'PerfOptions') -Name CpuPriorityClass -ErrorAction SilentlyContinue).CpuPriorityClass
  return ($v -eq 3 -or $v -eq 4)
}
function PickExe([string]$dir, [string]$hint){
  if(-not (Test-Path -LiteralPath $dir)){ return $null }
  $exes = Get-ChildItem -LiteralPath $dir -Recurse -Depth 2 -Filter *.exe -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -notmatch $JUNK }
  if(-not $exes){ return $null }
  $h = ($hint -replace '[^A-Za-z0-9]','')
  if($h){ $m = $exes | Where-Object { ($_.BaseName -replace '[^A-Za-z0-9]','') -ieq $h } | Select-Object -First 1; if($m){ return $m } }
  $root = $exes | Where-Object { $_.DirectoryName -ieq $dir } | Sort-Object Length -Descending | Select-Object -First 1
  if($root){ return $root }
  return ($exes | Sort-Object Length -Descending | Select-Object -First 1)
}

function FileToPngB64([string]$path){
  try {
    $img = [System.Drawing.Image]::FromFile($path)
    $ms = New-Object System.IO.MemoryStream
    $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $b = [Convert]::ToBase64String($ms.ToArray())
    $img.Dispose(); $ms.Dispose()
    if($b){ return $b }
  } catch {}
  return $null
}
# Icone OFICIAL do jogo pelo cache da Steam: librarycache\<appid>\<hash40>.jpg
# (o .exe pode ter o icone do anti-cheat/launcher, entao a Steam tem prioridade).
function SteamIcon([string]$steamRoot, [string]$appid){
  if(-not $appid){ return $null }
  $lc = Join-Path $steamRoot 'appcache\librarycache'
  $folder = Join-Path $lc $appid
  if(Test-Path -LiteralPath $folder){
    $cand = Get-ChildItem -LiteralPath $folder -Filter *.jpg -File -ErrorAction SilentlyContinue | Where-Object { $_.BaseName -match '^[0-9a-f]{40}$' } | Sort-Object Length | Select-Object -First 1
    if($cand){ $b = FileToPngB64 $cand.FullName; if($b){ return $b } }
  }
  $flat = Join-Path $lc ($appid + '_icon.jpg')
  if(Test-Path -LiteralPath $flat){ $b = FileToPngB64 $flat; if($b){ return $b } }
  return $null
}

$games = New-Object System.Collections.ArrayList

# ---------- Steam ----------
$steam = (Get-ItemProperty 'HKCU:\Software\Valve\Steam' -Name SteamPath -ErrorAction SilentlyContinue).SteamPath
if(-not $steam){ $steam = (Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\Valve\Steam' -Name InstallPath -ErrorAction SilentlyContinue).InstallPath }
if($steam){
  $libs = New-Object System.Collections.ArrayList
  [void]$libs.Add($steam)
  $vdf = Join-Path $steam 'steamapps\libraryfolders.vdf'
  if(Test-Path $vdf){
    $raw = Get-Content -LiteralPath $vdf -Raw -Encoding UTF8
    foreach($m in [regex]::Matches($raw, '"path"\s+"([^"]+)"')){ [void]$libs.Add($m.Groups[1].Value.Replace('\\','\')) }
  }
  foreach($lib in ($libs | Select-Object -Unique)){
    $sa = Join-Path $lib 'steamapps'
    foreach($acf in (Get-ChildItem -LiteralPath $sa -Filter 'appmanifest_*.acf' -File -ErrorAction SilentlyContinue)){
      $c = Get-Content -LiteralPath $acf.FullName -Raw -Encoding UTF8
      $nm = ([regex]::Match($c, '"name"\s+"([^"]+)"')).Groups[1].Value
      $idir = ([regex]::Match($c, '"installdir"\s+"([^"]+)"')).Groups[1].Value
      $appid = ([regex]::Match($c, '"appid"\s+"([^"]+)"')).Groups[1].Value
      if(-not $idir){ continue }
      $gdir = Join-Path (Join-Path $sa 'common') $idir
      $exe = PickExe $gdir $idir
      if($exe){
        $gi = SteamIcon $steam $appid
        if(-not $gi){ $gi = IconB64 $exe.FullName }
        [void]$games.Add([pscustomobject]@{ name=$nm; launcher='Steam'; exe=$exe.Name; path=$exe.FullName; dir=$gdir; appid=$appid; priority=(Prio $exe.Name); icon=$gi })
      }
    }
  }
}

# ---------- Epic ----------
$epicM = Join-Path $env:ProgramData 'Epic\EpicGamesLauncher\Data\Manifests'
if(Test-Path $epicM){
  foreach($it in (Get-ChildItem -LiteralPath $epicM -Filter *.item -File -ErrorAction SilentlyContinue)){
    $j = Get-Content -LiteralPath $it.FullName -Raw -Encoding UTF8 | ConvertFrom-Json
    if($j.LaunchExecutable -and $j.InstallLocation){
      $exe = Split-Path $j.LaunchExecutable -Leaf
      if($exe -match '\.exe$'){
        $full = Join-Path $j.InstallLocation $j.LaunchExecutable
        [void]$games.Add([pscustomobject]@{ name=$j.DisplayName; launcher='Epic'; exe=$exe; path=$full; dir=$j.InstallLocation; appid=$j.AppName; priority=(Prio $exe); icon=(IconB64 $full) })
      }
    }
  }
}

# dedup por executavel, ordenado por nome
$uniq = $games | Sort-Object name | Group-Object { $_.exe.ToLower() } | ForEach-Object { $_.Group[0] }
[pscustomobject]@{ ok=$true; games=@($uniq) } | ConvertTo-Json -Depth 5 -Compress
