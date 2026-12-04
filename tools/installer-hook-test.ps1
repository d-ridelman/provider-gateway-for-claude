# Checks the installer hook (crates/ctp-app/installer.nsh, ADR-028) on a temporary folder:
# PGC's shortcuts move to this version's icon file and keep their AUMID, a pin of another app
# and a file that is not a shortcut stay as they were, the icons of older versions go, a desktop
# shortcut made after the hook (the Finish page) moves too, and the uninstaller removes the rest.
# Needs Tauri's makensis and the NSIS helpers Tauri writes next to a generated installer
# (target\release\nsis\x64 after a release build); skips without them, as on GitHub CI.
#   .\tools\installer-hook-test.ps1 [-TauriNsis <dir with utils.nsh>]
param([string]$TauriNsis)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$makensis = Join-Path $env:LOCALAPPDATA 'tauri\NSIS\makensis.exe'
if (-not $TauriNsis) {
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }
    $TauriNsis = Join-Path $target 'release\nsis\x64'
}
if (-not (Test-Path $makensis) -or -not (Test-Path (Join-Path $TauriNsis 'utils.nsh'))) {
    Write-Host 'installer hook test: skipped (no Tauri makensis or generated NSIS helpers)'
    exit 0
}

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
using System.Text;
public static class HookLnk {
    [ComImport, Guid("00021401-0000-0000-C000-000000000046")] class CShellLink {}
    [ComImport, Guid("000214F9-0000-0000-C000-000000000046"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IShellLinkW {
        void GetPath(IntPtr a, int b, IntPtr c, int d); void GetIDList(out IntPtr p); void SetIDList(IntPtr p);
        void GetDescription(IntPtr a, int b); void SetDescription([MarshalAs(UnmanagedType.LPWStr)] string s);
        void GetWorkingDirectory(IntPtr a, int b); void SetWorkingDirectory([MarshalAs(UnmanagedType.LPWStr)] string s);
        void GetArguments(IntPtr a, int b); void SetArguments([MarshalAs(UnmanagedType.LPWStr)] string s);
        void GetHotkey(out short h); void SetHotkey(short h); void GetShowCmd(out int c); void SetShowCmd(int c);
        void GetIconLocation([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder s, int n, out int i);
        void SetIconLocation([MarshalAs(UnmanagedType.LPWStr)] string s, int i);
        void SetRelativePath([MarshalAs(UnmanagedType.LPWStr)] string s, int r); void Resolve(IntPtr h, int f);
        void SetPath([MarshalAs(UnmanagedType.LPWStr)] string s);
    }
    [StructLayout(LayoutKind.Sequential, Pack = 4)] struct PROPERTYKEY { public Guid fmtid; public uint pid; }
    [StructLayout(LayoutKind.Sequential)] struct PROPVARIANT { public ushort vt; ushort r1, r2, r3; public IntPtr p; IntPtr p2; }
    [ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IPropertyStore {
        void GetCount(out uint c); void GetAt(uint i, out PROPERTYKEY k); void GetValue(ref PROPERTYKEY k, out PROPVARIANT v);
        void SetValue(ref PROPERTYKEY k, ref PROPVARIANT v); void Commit();
    }
    static PROPERTYKEY AumidKey = new PROPERTYKEY { fmtid = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"), pid = 5 };
    public static void Make(string lnk, string target, string aumid) {
        var link = (IShellLinkW)new CShellLink();
        link.SetPath(target);
        var v = new PROPVARIANT { vt = 31, p = Marshal.StringToCoTaskMemUni(aumid) }; // VT_LPWSTR
        var store = (IPropertyStore)link;
        store.SetValue(ref AumidKey, ref v);
        store.Commit();
        Marshal.FreeCoTaskMem(v.p);
        ((IPersistFile)link).Save(lnk, true);
    }
    // "<icon path>,<index>|<AUMID>"
    public static string Read(string lnk) {
        var link = (IShellLinkW)new CShellLink();
        ((IPersistFile)link).Load(lnk, 0);
        var s = new StringBuilder(1024); int i;
        link.GetIconLocation(s, s.Capacity, out i);
        PROPVARIANT v; ((IPropertyStore)link).GetValue(ref AumidKey, out v);
        string aumid = v.vt == 31 ? Marshal.PtrToStringUni(v.p) : "";
        return s + "," + i + "|" + aumid;
    }
}
'@

$dir = Join-Path ([IO.Path]::GetTempPath()) "pgc-installer-hook-test-$PID"
$inst = Join-Path $dir 'inst'
$pins = Join-Path $dir 'pins'
$sm = Join-Path $dir 'start.lnk'
$desk = Join-Path $dir 'desktop.lnk'
$mine = Join-Path $pins 'PGC.lnk'
$other = Join-Path $pins 'Other.lnk'
$icon = Join-Path $root 'crates\ctp-app\icons\icon.ico'

function Assert-That([bool]$Ok, [string]$What) { if (-not $Ok) { throw "installer hook test: $What" } }
function Invoke-Hook([string]$Version, [switch]$Uninstall, [switch]$LateDesktop) {
    $out = Join-Path $dir "hook-$Version.exe"
    $defs = @("/DTAURI_NSIS=$TauriNsis", "/DVERSION=$Version", "/DINST=$inst", "/DSM=$sm", "/DDESK=$desk", "/DPINS=$pins", "/DOUT=$out")
    if ($Uninstall) { $defs += '/DUNINSTALL' }
    if ($LateDesktop) { $defs += '/DLATE_DESKTOP' }
    $log = & $makensis /V2 @defs (Join-Path $PSScriptRoot 'installer-hook-test.nsi') 2>&1
    if ($LASTEXITCODE) { throw "installer hook test: makensis failed:`n$($log -join "`n")" }
    $p = Start-Process $out -Wait -PassThru
    Assert-That ($p.ExitCode -eq 0) "hook $Version exited with $($p.ExitCode)"
}
function Get-IconFile([string]$Version) { Join-Path $inst "icon-$Version.ico" }

try {
    New-Item -ItemType Directory -Force $inst, $pins | Out-Null
    $app = Join-Path $inst 'app.exe'
    Set-Content $app '' -NoNewline
    [HookLnk]::Make($sm, $app, 'test.pgc')
    [HookLnk]::Make($desk, $app, 'test.pgc')
    [HookLnk]::Make($mine, $app, 'test.pgc')
    [HookLnk]::Make($other, (Join-Path $env:SystemRoot 'notepad.exe'), 'test.other')
    $otherBefore = (Get-FileHash $other).Hash

    foreach ($v in '1.0.0', '1.0.1') {
        Invoke-Hook $v
        $file = Get-IconFile $v
        Assert-That (Test-Path $file) "icon-$v.ico was not installed"
        Assert-That ((Get-FileHash $file).Hash -eq (Get-FileHash $icon).Hash) "icon-$v.ico is not the app icon"
        foreach ($l in $sm, $desk, $mine) {
            $got = [HookLnk]::Read($l)
            Assert-That ($got -eq "$file,0|test.pgc") "$([IO.Path]::GetFileName($l)) is '$got', not '$file,0|test.pgc'"
        }
        Assert-That ((Get-FileHash $other).Hash -eq $otherBefore) 'a pin of another app was changed'
    }
    Assert-That (-not (Test-Path (Get-IconFile '1.0.0'))) 'the icon of the older version was not deleted'

    # A file that is not a shortcut stays as it is.
    Set-Content $desk 'not a shortcut' -NoNewline
    Invoke-Hook '1.0.2'
    Assert-That ((Get-Content $desk -Raw) -eq 'not a shortcut') 'a file that is not a shortcut was overwritten'
    Assert-That ([HookLnk]::Read($sm) -eq "$(Get-IconFile '1.0.2'),0|test.pgc") 'the Start-menu shortcut did not move to 1.0.2'

    # The Finish page makes the desktop shortcut after the hook; .onGUIEnd points it at the icon.
    Remove-Item $desk
    Invoke-Hook '1.0.3' -LateDesktop
    $got = [HookLnk]::Read($desk)
    Assert-That ($got -eq "$(Get-IconFile '1.0.3'),0|") "the desktop shortcut made after the hook is '$got'"

    Invoke-Hook 'u' -Uninstall
    Assert-That (-not (Get-ChildItem $inst -Filter 'icon-*.ico')) 'the uninstaller left icon files'
    Write-Host 'installer hook test: ok'
} finally {
    Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
}
