# Creates the "Agent Desk Pi" Start menu shortcut (and its icon) that starts the app through
# scripts\launch.vbs. Pin it to the taskbar from the Start menu: right-click > Pin to taskbar.
# The old app's "Agent Desk" shortcut is left alone.
#
#   powershell -ExecutionPolicy Bypass -File scripts\install-shortcut.ps1 [-Desktop] [-Build]
#   npm run shortcut   (the same with -Build)
#
# -OutDir makes the shortcut in that folder only (the Start menu, the desktop and the taskbar
# are not touched).
#
# In a source checkout the shortcut starts target\release\ad-server.exe (through launch.vbs).
# Without that build the script stops and says how to make it; -Build makes it (and the UI, when
# web\dist is missing) first.
#
# The shortcut carries the AppUserModelID of the app window, so the running window groups under
# the pinned icon instead of appearing as a separate Edge button. Edge derives it from the
# window's profile folder in the data folder, agent-desk-pi (crates/ad-server/src/browser.rs,
# whose test checks this value). The old app's profile folder is browser-profile
# (MSEdge.127.0.0.1_/.browserprole.Default): this app used it at first, and its windows then
# grouped with the old app's.
param(
  [string]$AppUserModelId = 'MSEdge.127.0.0.1_/.agentdeskpi.Default',
  [switch]$Desktop,
  [switch]$Build,
  [string]$OutDir
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$name = 'Agent Desk Pi'

# ------------------------------------------------------------------ program
# As launch.vbs looks for it: an install's program, else a checkout's release build.
$installed = Join-Path $root 'agent-desk-pi.exe'
$built = Join-Path $root 'target\release\ad-server.exe'
$checkout = (Test-Path -LiteralPath (Join-Path $root 'Cargo.toml')) -and
  (Test-Path -LiteralPath (Join-Path $root 'crates\ad-server\Cargo.toml'))
if (-not (Test-Path -LiteralPath $installed) -and $checkout) {
  if ($Build) {
    if (-not (Test-Path -LiteralPath (Join-Path $root 'web\dist\index.html'))) {
      Write-Output 'building the UI (npm run build)'
      Push-Location $root
      try { & npm run build; if ($LASTEXITCODE -ne 0) { throw 'npm run build failed' } } finally { Pop-Location }
    }
    if (-not (Test-Path -LiteralPath $built)) {
      Write-Output 'building the program (cargo build --release -p ad-server)'
      # Into target\ even when CARGO_TARGET_DIR points elsewhere: the shortcut starts it there.
      & cargo build --release -p ad-server --bin ad-server --manifest-path (Join-Path $root 'Cargo.toml') --target-dir (Join-Path $root 'target')
      if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    }
  }
  if (-not (Test-Path -LiteralPath $built)) {
    throw "The release build was not found: $built`nBuild it first (cargo build --release -p ad-server), or run: npm run shortcut"
  }
} elseif (-not (Test-Path -LiteralPath $installed)) {
  throw "Agent Desk Pi was not found in $root"
}

# ------------------------------------------------------------------ icon
$picture = @('web\dist\apple-touch-icon.png', 'web\public\apple-touch-icon.png') |
  ForEach-Object { Join-Path $root $_ } | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if (-not $picture) { throw "apple-touch-icon.png was not found under $root\web" }

function New-AppIcon([string]$File) {
  Add-Type -AssemblyName System.Drawing
  $source = [System.Drawing.Image]::FromFile($File)
  $sizes = 16, 24, 32, 48, 64, 128, 256
  try {
    $frames = foreach ($size in $sizes) {
      $bitmap = New-Object System.Drawing.Bitmap $size, $size
      $g = [System.Drawing.Graphics]::FromImage($bitmap)
      $stream = New-Object System.IO.MemoryStream
      try {
        $g.InterpolationMode = 'HighQualityBicubic'
        $g.PixelOffsetMode = 'HighQuality'
        $g.DrawImage($source, 0, 0, $size, $size)
        $bitmap.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
        ,@($size, $stream.ToArray())
      } finally {
        $stream.Dispose()
        $g.Dispose()
        $bitmap.Dispose()
      }
    }
  } finally {
    $source.Dispose()
  }
  # ICO container holding PNG frames.
  $out = New-Object System.IO.MemoryStream
  $w = New-Object System.IO.BinaryWriter $out
  $w.Write([UInt16]0); $w.Write([UInt16]1); $w.Write([UInt16]$frames.Count)
  $offset = 6 + 16 * $frames.Count
  foreach ($frame in $frames) {
    $size = $frame[0]; $data = $frame[1]
    $dim = if ($size -ge 256) { 0 } else { $size }
    $w.Write([byte]$dim); $w.Write([byte]$dim); $w.Write([byte]0); $w.Write([byte]0)
    $w.Write([UInt16]1); $w.Write([UInt16]32)
    $w.Write([UInt32]$data.Length); $w.Write([UInt32]$offset)
    $offset += $data.Length
  }
  foreach ($frame in $frames) { $w.Write([byte[]]$frame[1]) }
  $w.Flush()
  ,$out.ToArray()
}

# Windows caches shortcut icons by file path, so a redrawn icon under the old name keeps
# showing the old picture. The name carries a hash of the image instead. Older icons stay for
# shortcuts this script did not refresh. The icons folder is not part of a release, so updates
# keep it.
$iconBytes = New-AppIcon $picture
$sha = [System.Security.Cryptography.SHA256]::Create()
$hash = [System.BitConverter]::ToString($sha.ComputeHash($iconBytes)).Replace('-', '').Substring(0, 8).ToLower()
$icons = Join-Path $root 'icons'
New-Item -ItemType Directory -Force $icons | Out-Null
$icon = Join-Path $icons "agent-desk-pi-$hash.ico"
if (-not (Test-Path -LiteralPath $icon)) { [System.IO.File]::WriteAllBytes($icon, $iconBytes) }

# ------------------------------------------------------------------ shortcut
$wscript = Join-Path $env:SystemRoot 'System32\wscript.exe'
$launcher = Join-Path $root 'scripts\launch.vbs'

if ($OutDir) {
  New-Item -ItemType Directory -Force $OutDir | Out-Null
  $targets = @(Join-Path (Resolve-Path -LiteralPath $OutDir).Path "$name.lnk")
} else {
  $targets = @(Join-Path ([Environment]::GetFolderPath('Programs')) "$name.lnk")
  if ($Desktop) { $targets += Join-Path ([Environment]::GetFolderPath('Desktop')) "$name.lnk" }
  # A taskbar pin is a copy of the shortcut taken when it was pinned; refresh it too.
  $pinned = Join-Path $env:APPDATA "Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar\$name.lnk"
  if (Test-Path -LiteralPath $pinned) { $targets += $pinned }
}

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class AgentDeskPiShortcut {
  [StructLayout(LayoutKind.Sequential, Pack = 4)]
  struct PROPERTYKEY { public Guid fmtid; public uint pid; }
  [StructLayout(LayoutKind.Explicit, Size = 24)]
  struct PROPVARIANT { [FieldOffset(0)] public ushort vt; [FieldOffset(8)] public IntPtr pointer; }
  [ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  interface IPropertyStore {
    void GetCount(out uint count);
    void GetAt(uint index, out PROPERTYKEY key);
    void GetValue(ref PROPERTYKEY key, out PROPVARIANT value);
    void SetValue(ref PROPERTYKEY key, ref PROPVARIANT value);
    void Commit();
  }
  [DllImport("shell32.dll", CharSet = CharSet.Unicode, PreserveSig = false)]
  static extern void SHGetPropertyStoreFromParsingName(string path, IntPtr context, int flags, ref Guid iid, out IPropertyStore store);

  public static void SetAppUserModelId(string shortcut, string id) {
    Guid iid = typeof(IPropertyStore).GUID;
    IPropertyStore store;
    SHGetPropertyStoreFromParsingName(shortcut, IntPtr.Zero, 2 /* GPS_READWRITE */, ref iid, out store);
    PROPERTYKEY key = new PROPERTYKEY { fmtid = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"), pid = 5 };
    PROPVARIANT value = new PROPVARIANT { vt = 31 /* VT_LPWSTR */, pointer = Marshal.StringToCoTaskMemUni(id) };
    try {
      store.SetValue(ref key, ref value);
      store.Commit();
    } finally {
      Marshal.FreeCoTaskMem(value.pointer);
      Marshal.ReleaseComObject(store);
    }
  }
}
'@

$shell = New-Object -ComObject WScript.Shell
foreach ($path in $targets) {
  $link = $shell.CreateShortcut($path)
  $link.TargetPath = $wscript
  $link.Arguments = '"' + $launcher + '"'
  $link.WorkingDirectory = $root
  $link.IconLocation = "$icon,0"
  $link.Description = $name
  $link.Save()
  [AgentDeskPiShortcut]::SetAppUserModelId($path, $AppUserModelId)
  Write-Output "shortcut: $path"
}

# Ask Explorer to redraw the updated shortcut icons.
if (-not $OutDir) {
  $ie4uinit = Join-Path $env:SystemRoot 'System32\ie4uinit.exe'
  if (Test-Path -LiteralPath $ie4uinit) { & $ie4uinit -show }
}
