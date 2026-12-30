param(
  [string]$OutDir,
  [string]$Exe,
  [string]$ImgDir,
  [string]$Tag = 'v',
  [string[]]$Keys,
  [int]$TargetPid = 0,
  [long]$TargetHwnd = 0,
  [string]$ShotName
)
$ErrorActionPreference = 'Continue'
$script:ShotFailures = @()
$Root = Split-Path -Parent $PSScriptRoot
if (-not $OutDir) { $OutDir = Join-Path $PSScriptRoot 'audit' }
if (-not $Exe) { $Exe = Join-Path $Root 'target\release\kakaview.exe' }
if (-not $ImgDir) { $ImgDir = Join-Path $Root 'assets' }
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class Cap {
 [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr v);
 [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
 public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
 [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
 [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hWnd);
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
 [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hWnd, IntPtr hdc, uint flags);
 [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
 [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr hWnd, IntPtr after, int x,int y,int cx,int cy,uint flags);
 [DllImport("user32.dll")] public static extern bool SetCursorPos(int x,int y);
 [DllImport("user32.dll")] public static extern uint MapVirtualKeyW(uint uCode, uint uMapType);
 [DllImport("user32.dll", SetLastError=true)] public static extern uint SendInput(uint nInputs, INPUT[] pInputs, int cbSize);
 [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L,T,R,B; }
 [DllImport("user32.dll")] public static extern IntPtr LoadKeyboardLayoutW(string pwszKLID, uint Flags);
 [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
 [StructLayout(LayoutKind.Explicit, Size = 40)]
 public struct INPUT {
   [FieldOffset(0)] public uint type;
   [FieldOffset(8)] public ushort wVk;
   [FieldOffset(10)] public ushort wScan;
   [FieldOffset(12)] public uint dwFlags;
   [FieldOffset(16)] public uint time;
   [FieldOffset(24)] public IntPtr dwExtraInfo;
 }
}
"@
[Cap]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

function FindWin([int]$procId) {
  for ($i = 0; $i -lt 30; $i++) {
    $script:found = [IntPtr]::Zero
    $targetPid = [uint32]$procId
    $cb = [Cap+EnumWindowsProc]{
      param($hWnd, $l)
      $pp = [uint32]0; [Cap]::GetWindowThreadProcessId($hWnd, [ref]$pp) | Out-Null
      if ($pp -eq $targetPid -and [Cap]::IsWindowVisible($hWnd)) {
        $r = New-Object Cap+RECT; [Cap]::GetWindowRect($hWnd, [ref]$r) | Out-Null
        $w = $r.R - $r.L; $h = $r.B - $r.T
        if ($w * $h -gt 120000) { $script:found = $hWnd; return $false }
      }
      return $true
    }
    [Cap]::EnumWindows($cb, [IntPtr]::Zero) | Out-Null
    if ($script:found -ne [IntPtr]::Zero) { return $script:found }
    $proc = Get-Process -Id $procId -ErrorAction SilentlyContinue
    if ($proc -and $proc.MainWindowHandle -ne [IntPtr]::Zero) { return $proc.MainWindowHandle }
    Start-Sleep -Milliseconds 300
  }
  return [IntPtr]::Zero
}
function Shot([IntPtr]$h, [string]$name) {
  if ($h -eq [IntPtr]::Zero) {
    Write-Output "$name FAILED: no window"
    $script:ShotFailures += "$name : no window"
    return
  }
  $r = New-Object Cap+RECT; [Cap]::GetWindowRect($h, [ref]$r) | Out-Null
  $w = $r.R - $r.L; $hh = $r.B - $r.T
  if ($w -le 0 -or $hh -le 0) {
    Write-Output "$name FAILED: 0x0"
    $script:ShotFailures += "$name : window size 0x0"
    return
  }
  $bmp = New-Object System.Drawing.Bitmap($w, $hh)
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $hdc = $g.GetHdc(); $ok = [Cap]::PrintWindow($h, $hdc, 2); $g.ReleaseHdc($hdc)
  if (-not $ok) {
    $g.CopyFromScreen($r.L, $r.T, 0, 0, (New-Object System.Drawing.Size($w, $hh)))
  }
  $g.Dispose()
  $path = Join-Path $OutDir "$Tag-$name.png"
  $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png); $bmp.Dispose()
  Write-Output "$name ${w}x${hh} -> $path"
}

$script:NamedVk = @{
  'CTRL' = 0xA2; 'CONTROL' = 0xA2; 'LCTRL' = 0xA2; 'SHIFT' = 0xA0; 'LShift' = 0xA0
  'ALT' = 0xA4; 'MENU' = 0xA4; 'WIN' = 0x5B
  'ESC' = 0x1B; 'ESCAPE' = 0x1B; 'SPACE' = 0x20; 'ENTER' = 0x0D; 'RETURN' = 0x0D
  'TAB' = 0x09; 'BACKSPACE' = 0x08; 'BKSP' = 0x08
  'LEFT' = 0x25; 'UP' = 0x26; 'RIGHT' = 0x27; 'DOWN' = 0x28
  'HOME' = 0x24; 'END' = 0x23; 'PGUP' = 0x21; 'PGDN' = 0x22
  'DELETE' = 0x2E; 'DEL' = 0x2E; 'INSERT' = 0x2D; 'INS' = 0x2D
  'SLASH' = 0xBF; 'FORWARD_SLASH' = 0xBF; 'BACKSLASH' = 0xDC
  'MINUS' = 0xBD; 'EQUAL' = 0xBB; 'PERIOD' = 0xBE; 'DOT' = 0xBE; 'COMMA' = 0xBC
  'SEMICOLON' = 0xBA; 'PLUS' = 0xBB; 'CAPSLOCK' = 0x14
}
$script:ExtendedVks = @(0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2D, 0x2E, 0x5B, 0xA3, 0xA5)

function Resolve-Vk([string]$token) {
  $t = $token.Trim()
  if ($t.Length -eq 1) {
    $ch = $t.ToUpperInvariant()[0]
    if ($ch -ge 'A' -and $ch -le 'Z') { return [int]$ch }
    if ($ch -ge '0' -and $ch -le '9') { return [int]$ch }
    if ($ch -eq '/') { return 0xBF }
    if ($ch -eq ',') { return 0xBC }
    if ($ch -eq '.') { return 0xBE }
    if ($ch -eq ';') { return 0xBA }
    if ($ch -eq '-') { return 0xBD }
    if ($ch -eq '=') { return 0xBB }
  }
  $up = $t.ToUpperInvariant()
  if ($script:NamedVk.ContainsKey($up)) { return [int]$script:NamedVk[$up] }
  if ($up -match '^F([1-9]|1[0-2])$') { return 0x70 + ([int]$Matches[1] - 1) }
  if ($up -match '^0x[0-9a-fA-F]+$') { return [Convert]::ToInt32($up, 16) }
  if ($up -match '^\d+$') { return [int]$up }
  throw "Unknown key token: '$token'"
}

function Send-VkEvent([int]$vk, [bool]$down) {
  $inp = New-Object Cap+INPUT
  $inp.type = 1
  $inp.wVk = [uint16]$vk
  $inp.wScan = [uint16][Cap]::MapVirtualKeyW([uint32]$vk, 0)
  $flags = 0x0008 # KEYEVENTF_SCANCODE
  if ($script:ExtendedVks -contains $vk) { $flags = $flags -bor 0x0001 }
  if (-not $down) { $flags = $flags -bor 0x0002 } # KEYEVENTF_KEYUP
  $inp.dwFlags = [uint32]$flags
  $inp.time = 0
  $inp.dwExtraInfo = [IntPtr]::Zero
  $arr = @($inp)
  $sent = [Cap]::SendInput(1, $arr, [Runtime.InteropServices.Marshal]::SizeOf([type][Cap+INPUT]))
  if ($sent -ne 1) {
    throw "SendInput failed for vk=0x$('{0:X2}' -f $vk) down=$down (lastError=$([Runtime.InteropServices.Marshal]::GetLastWin32Error()))"
  }
}

function FocusWindow([IntPtr]$h) {
  if ($h -eq [IntPtr]::Zero) { throw "Cannot focus null window handle" }
  if ([Cap]::IsIconic($h)) { [Cap]::ShowWindow($h, 9) | Out-Null }
  else { [Cap]::ShowWindow($h, 5) | Out-Null }
  [Cap]::SetForegroundWindow($h) | Out-Null
  for ($i = 0; $i -lt 20; $i++) {
    if ([Cap]::GetForegroundWindow() -eq $h) { return $true }
    Start-Sleep -Milliseconds 50
    [Cap]::SetForegroundWindow($h) | Out-Null
  }
  $fg = [Cap]::GetForegroundWindow()
  if ($fg -ne $h) { Write-Warning "Foreground window is $fg, expected $h" }
  return ($fg -eq $h)
}

function PrepareKeyboard([IntPtr]$h) {
  FocusWindow $h | Out-Null
  # Ensure the target thread is on a US layout so an active CJK IME cannot swallow Ctrl/Shift chords.
  $enUs = [Cap]::LoadKeyboardLayoutW('00000409', 0)
  if ($enUs -ne [IntPtr]::Zero) {
    [Cap]::PostMessageW($h, 0x0050, [IntPtr]::Zero, $enUs) | Out-Null
    Start-Sleep -Milliseconds 120
  }
}

function Key([IntPtr]$h, $key) {
  PrepareKeyboard $h
  $mods = @()
  $main = 0
  if ($key -is [int] -or $key -is [long]) {
    $main = [int]$key
  } else {
    $spec = ([string]$key).Trim()
    $parts = @()
    if ($spec -eq '+') { $parts = @('+') }
    else { $parts = $spec.Split('+') }
    for ($i = 0; $i -lt $parts.Count - 1; $i++) {
      $mk = Resolve-Vk $parts[$i]
      if ($mk -in @(0xA2, 0x11)) { $mods += 0xA2 }
      elseif ($mk -in @(0xA0, 0x10)) { $mods += 0xA0 }
      elseif ($mk -in @(0xA4, 0x12)) { $mods += 0xA4 }
      else { $mods += $mk }
    }
    $main = Resolve-Vk $parts[$parts.Count - 1]
  }
  try {
    foreach ($m in $mods) {
      Send-VkEvent $m $true
      Start-Sleep -Milliseconds 35
    }
    Send-VkEvent $main $true
    Start-Sleep -Milliseconds 40
    Send-VkEvent $main $false
    Start-Sleep -Milliseconds 35
  } finally {
    for ($i = $mods.Count - 1; $i -ge 0; $i--) {
      Send-VkEvent $mods[$i] $false
      Start-Sleep -Milliseconds 25
    }
  }
  Start-Sleep -Milliseconds 140
}

function TypeText([IntPtr]$h, [string]$text) {
  PrepareKeyboard $h
  foreach ($c in $text.ToCharArray()) {
    $needShift = $false
    $vk = 0
    if ($c -ge 'a' -and $c -le 'z') { $vk = [int][char]$c - 32 }
    elseif ($c -ge 'A' -and $c -le 'Z') { $vk = [int]$c; $needShift = $true }
    elseif ($c -ge '0' -and $c -le '9') { $vk = [int]$c }
    elseif ($c -eq ' ') { $vk = 0x20 }
    elseif ($c -eq '.') { $vk = 0xBE }
    elseif ($c -eq ',') { $vk = 0xBC }
    elseif ($c -eq '-') { $vk = 0xBD }
    elseif ($c -eq '/') { $vk = 0xBF }
    elseif ($c -eq '_') { $vk = 0xBD; $needShift = $true }
    else { continue }
    if ($needShift) { Send-VkEvent 0xA0 $true; Start-Sleep -Milliseconds 20 }
    Send-VkEvent $vk $true
    Start-Sleep -Milliseconds 15
    Send-VkEvent $vk $false
    if ($needShift) { Send-VkEvent 0xA0 $false }
    Start-Sleep -Milliseconds 30
  }
}

function MoveMouse([IntPtr]$h, [int]$x, [int]$y) {
  $r = New-Object Cap+RECT; [Cap]::GetWindowRect($h, [ref]$r) | Out-Null
  [Cap]::SetCursorPos($r.L + $x, $r.T + $y) | Out-Null
  Start-Sleep -Milliseconds 250
}
function KillApp($p) {
  if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
  Start-Sleep -Milliseconds 600
}

if ($Keys -and $Keys.Count -gt 0) {
  $target = [IntPtr]$TargetHwnd
  if ($target -eq [IntPtr]::Zero -and $TargetPid -gt 0) { $target = FindWin $TargetPid }
  if ($target -eq [IntPtr]::Zero) { throw "No target window found (-TargetPid or -TargetHwnd required with -Keys)" }
  $idx = 0
  foreach ($k in $Keys) {
    if ($k -match '^TEXT:(.+)$') { TypeText $target $Matches[1] }
    else { Key $target $k }
    $idx++
  }
  Start-Sleep -Milliseconds 400
  if (-not $ShotName) {
    $last = ($Keys[-1] -replace '[^A-Za-z0-9]+', '-').Trim('-')
    if (-not $last) { $last = 'key' }
    $ShotName = "keys-$last"
  }
  Shot $target $ShotName
  Write-Output "sent $($Keys.Count) key chord(s) -> window $target"
  if ($script:ShotFailures.Count -gt 0) {
    Write-Error ("Screenshot failures: " + ($script:ShotFailures -join '; '))
    exit 1
  }
  exit 0
}

$VK_RIGHT = 0x27; $VK_B = 0x42; $VK_I = 0x49; $VK_SLASH = 0xBF; $VK_ESC = 0x1B; $VK_F2 = 0x71

foreach ($theme in @('Dark', 'Light')) {
  $cfg = Join-Path $OutDir "cfg-$theme"
  New-Item -ItemType Directory -Force -Path $cfg | Out-Null
  [System.IO.File]::WriteAllText(
    (Join-Path $cfg 'config.json'),
    "{ `"ui_theme`":`"$theme`",`"canvas_bg`":`"White`",`"toolbar_pinned`":false,`"info_open`":false,`"thumb_open`":false }",
    (New-Object System.Text.UTF8Encoding($false)))
  $env:KAKAVIEW_CONFIG_DIR = $cfg

  # 1. 首页
  $p = Start-Process -FilePath $Exe -ArgumentList '--isolated' -PassThru
  Start-Sleep -Seconds 4
  $h = FindWin $p.Id
  [Cap]::ShowWindow($h, 9) | Out-Null
  [Cap]::SetWindowPos($h, [IntPtr]::Zero, 120, 80, 1440, 900, 0x0040) | Out-Null
  [Cap]::SetForegroundWindow($h) | Out-Null
  MoveMouse $h 720 840
  Start-Sleep -Seconds 1
  Shot $h "$theme-1-home"
  KillApp $p

  # 2. 看图
  $p = Start-Process -FilePath $Exe -ArgumentList "--isolated `"$ImgDir`"" -PassThru
  Start-Sleep -Seconds 5
  $h = FindWin $p.Id
  [Cap]::ShowWindow($h, 9) | Out-Null
  [Cap]::SetWindowPos($h, [IntPtr]::Zero, 120, 80, 1440, 900, 0x0040) | Out-Null
  [Cap]::SetForegroundWindow($h) | Out-Null
  MoveMouse $h 720 450
  Key $h $VK_RIGHT
  Key $h $VK_RIGHT
  Key $h $VK_RIGHT
  Start-Sleep -Seconds 2
  # 2-default：鼠标移到底部唤醒工具条
  MoveMouse $h 700 865
  Start-Sleep -Milliseconds 600
  Shot $h "$theme-2-default"
  # 3-panels：B + I 双抽屉
  Key $h $VK_B
  Key $h $VK_I
  MoveMouse $h 700 865
  Start-Sleep -Seconds 2
  Shot $h "$theme-3-panels"
  # 4-panels-no-toolbar：鼠标移到画布上方远离工具条，等工具条自动隐藏后的纯净抽屉
  MoveMouse $h 500 350
  Start-Sleep -Seconds 5
  Shot $h "$theme-4-panels-autohide"
  # 关掉抽屉回到默认，再 Shift+H 纯净看图
  Key $h $VK_I
  Key $h $VK_B
  MoveMouse $h 700 450
  Start-Sleep -Seconds 3
  Shot $h "$theme-5-clean-idle"
  Key $h 'SHIFT+H'
  Start-Sleep -Seconds 1
  Shot $h "$theme-6-pure-mode"
  Key $h $VK_ESC
  Start-Sleep -Seconds 1
  # 7-help
  Key $h $VK_SLASH
  Start-Sleep -Seconds 2
  Shot $h "$theme-7-help"
  Key $h $VK_SLASH
  Start-Sleep -Milliseconds 500
  # 8-narrow：窄窗口
  [Cap]::SetWindowPos($h, [IntPtr]::Zero, 120, 80, 900, 760, 0x0040) | Out-Null
  MoveMouse $h 450 720
  Start-Sleep -Seconds 1
  Shot $h "$theme-8-narrow"

  # 9-more-menu: click ellipsis in toolbar
  Add-Type @"
using System;
using System.Runtime.InteropServices;
public class M { [DllImport("user32.dll")] public static extern void mouse_event(uint f,int x,int y,uint d,IntPtr e); }
"@
  $wr = New-Object Cap+RECT; [Cap]::GetWindowRect($h, [ref]$wr) | Out-Null
  # 当前底栏：pad 8 + pager 108 + sep 9 + 4*32 + pct 50 + sep 9 + 4*32（左右旋/横翻/更多）= 521 的前半
  # 总宽 = 16 + 108 + 27 + 4*32 + 50 + 32*8 = 701，居中后 more 在 total_w/2 - (8 按钮 + 尾组距离) 处
  # 从右数：pin(32) + fullscreen(32) + thumb(32) + info(32) + fav(32) + sep(9) = 169，more 中心距右缘 = 169 + 16 = 185
  $mx = [int](($wr.R - $wr.L) / 2 + 350.5 - 185)
  $my = [int](($wr.B - $wr.T) - 22 - 22)
  MoveMouse $h ($wr.R - $wr.L - 650) ([int](($wr.B - $wr.T) - 36))
  [Cap]::SetCursorPos($wr.L + $mx, $wr.T + $my) | Out-Null
  Start-Sleep -Milliseconds 200
  [M]::mouse_event(2, 0, 0, 0, [IntPtr]::Zero)
  Start-Sleep -Milliseconds 60
  [M]::mouse_event(4, 0, 0, 0, [IntPtr]::Zero)
  Start-Sleep -Seconds 1
  Shot $h "$theme-9-more-menu"
  Key $h $VK_ESC

  KillApp $p
}
Write-Output "done -> $OutDir"
if ($script:ShotFailures.Count -gt 0) {
  Write-Error ("Screenshot failures ($($script:ShotFailures.Count)): " + ($script:ShotFailures -join '; '))
  exit 1
}
