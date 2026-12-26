# Windows version of script/limit-target-size, which explains why this is needed.
#
# Usage: script\limit-target-size.ps1 [limit in GB, 35 by default]
param (
    [ValidateRange(0, 10000)]
    [int]$LimitGB = 35
)

$ErrorActionPreference = "Stop"
$target = Join-Path (Split-Path -Parent $PSScriptRoot) "target"

# Cargo hard links many of its files, so they are counted once, as `du` does.
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class FolderSize {
    [StructLayout(LayoutKind.Sequential, Pack = 4)]
    struct FileInformation {
        public uint Attributes;
        public long Created, Accessed, Written;
        public uint Volume, SizeHigh, SizeLow, Links, IndexHigh, IndexLow;
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern SafeFileHandle CreateFileW(string path, uint access, uint share, IntPtr security,
        uint creation, uint flags, IntPtr template);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GetFileInformationByHandle(SafeFileHandle file, out FileInformation information);

    public static long Measure(string folder) {
        const uint ShareAll = 7, OpenExisting = 3;
        long total = 0;
        var seen = new HashSet<ulong>();
        foreach (var file in new DirectoryInfo(folder).EnumerateFiles("*", SearchOption.AllDirectories)) {
            FileInformation information;
            // No access rights are needed to read this, so files in use work too.
            using (var handle = CreateFileW(@"\\?\" + file.FullName, 0, ShareAll, IntPtr.Zero, OpenExisting, 0, IntPtr.Zero)) {
                if (handle.IsInvalid || !GetFileInformationByHandle(handle, out information)) {
                    total += file.Length;
                    continue;
                }
            }
            var index = ((ulong)information.IndexHigh << 32) | information.IndexLow;
            if (information.Links > 1 && !seen.Add(index)) continue;
            total += ((long)information.SizeHigh << 32) | information.SizeLow;
        }
        return total;
    }
}
'@

function Get-TargetSizeGB {
    if (-not (Test-Path $target)) { return 0 }
    return [math]::Floor([FolderSize]::Measure($target) / 1GB)
}

if (Get-Process -Name cargo -ErrorAction SilentlyContinue) {
    Write-Host "A build is running. Try again when it is done."
    exit 1
}

# Debug builds come first, because the release build takes far longer to redo.
# Only cargo's own folders are removed, so packaged apps in `target` stay.
foreach ($buildProfile in "debug", "release") {
    $size = Get-TargetSizeGB
    if ($size -le $LimitGB) { break }
    $folder = Join-Path $target $buildProfile
    if (-not (Test-Path $folder)) { continue }
    # Windows can't remove a program that is running, or files that it has open.
    $running = Get-Process | Where-Object { $_.Path -and $_.Path.StartsWith("$folder\", "OrdinalIgnoreCase") }
    if ($running) {
        Write-Host "Close $(($running.ProcessName | Sort-Object -Unique) -join ', ') first, which runs from target\$buildProfile."
        exit 1
    }
    Write-Host "target is $size GB, removing target\$buildProfile"
    Remove-Item -Recurse -Force $folder
}
Write-Host "target is $(Get-TargetSizeGB) GB"
