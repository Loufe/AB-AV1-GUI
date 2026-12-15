if ($IsWindows) {
    Add-Type -AssemblyName System.Drawing
    Add-Type @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class DesktopInput {
    [StructLayout(LayoutKind.Sequential)]
    public struct Point { public int X, Y; }
    [StructLayout(LayoutKind.Sequential)]
    public struct Rect { public int Left, Top, Right, Bottom; }

    [DllImport("user32.dll")]
    public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetClientRect(IntPtr window, out Rect rectangle);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool ClientToScreen(IntPtr window, ref Point point);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")]
    private static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern IntPtr FindWindow(string className, string title);
    [DllImport("user32.dll")]
    public static extern IntPtr GetDlgItem(IntPtr dialog, int id);
    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr window);
    [DllImport("user32.dll")]
    public static extern bool ShowWindow(IntPtr window, int command);

    public static Rect ClientBounds(IntPtr window) {
        Point origin = new Point();
        Rect rect;
        if (!GetClientRect(window, out rect) || !ClientToScreen(window, ref origin)) {
            throw new Win32Exception();
        }
        rect.Left = origin.X;
        rect.Top = origin.Y;
        rect.Right += origin.X;
        rect.Bottom += origin.Y;
        return rect;
    }

    [DllImport("user32.dll")]
    private static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);

    // Deliver the modifier across event frames so the editor receives Paste.
    public static void Paste() {
        keybd_event(0x11, 0, 0, UIntPtr.Zero);
        System.Threading.Thread.Sleep(120);
        keybd_event(0x56, 0, 0, UIntPtr.Zero);
        keybd_event(0x56, 0, 2, UIntPtr.Zero);
        System.Threading.Thread.Sleep(120);
        keybd_event(0x11, 0, 2, UIntPtr.Zero);
        System.Threading.Thread.Sleep(200);
    }

    public static void Click(int x, int y) {
        if (!SetCursorPos(x, y)) { throw new Win32Exception(); }
        // Allow the native event loop to deliver the new pointer location before the press.
        System.Threading.Thread.Sleep(180);
        mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero);
        System.Threading.Thread.Sleep(80);
        mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero);
        System.Threading.Thread.Sleep(200);
        SetCursorPos(0, 0);
    }
}
'@
}

function Save-DesktopImage($Window, [string] $Path) {
    if ($IsWindows) {
        $previous = [DesktopInput]::SetThreadDpiAwarenessContext([IntPtr](-4))
        try {
            $bounds = [DesktopInput]::ClientBounds($Window)
            $size = [Drawing.Size]::new(($bounds.Right - $bounds.Left), ($bounds.Bottom - $bounds.Top))
            $bitmap = [Drawing.Bitmap]::new($size.Width, $size.Height)
            try {
                $graphics = [Drawing.Graphics]::FromImage($bitmap)
                try { $graphics.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $size) }
                finally { $graphics.Dispose() }
                $bitmap.Save($Path, [Drawing.Imaging.ImageFormat]::Png)
            } finally { $bitmap.Dispose() }
        } finally { $null = [DesktopInput]::SetThreadDpiAwarenessContext($previous) }
    } else {
        import -window $Window $Path
    }
}

function Wait-DesktopText($Window, [string] $Pattern, [string] $Path, [int] $Seconds = 15) {
    $engine = (Get-Command tesseract -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1).Source
    if (!$engine -and $IsWindows) { $engine = Join-Path $env:ProgramFiles "Tesseract-OCR/tesseract.exe" }
    if (!$engine) { throw "Tesseract is required for desktop acceptance" }
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        Save-DesktopImage $Window $Path
        $threads = $env:OMP_THREAD_LIMIT
        try {
            $env:OMP_THREAD_LIMIT = "1"
            $lines = & $engine $Path stdout --psm 11 -l eng --dpi 96 tsv quiet |
                ConvertFrom-Csv -Delimiter "`t" |
                Where-Object { $_.level -eq "5" -and $_.text } |
                Group-Object block_num, par_num, line_num
        } finally { $env:OMP_THREAD_LIMIT = $threads }
        foreach ($line in $lines) {
            $words = $line.Group
            $text = $words.text -join " "
            $match = [regex]::Match($text, $Pattern, "IgnoreCase")
            if (!$match.Success) { continue }
            $column = 0
            $matched = foreach ($word in $words) {
                $end = $column + $word.text.Length
                if ($end -gt $match.Index -and $column -lt ($match.Index + $match.Length)) { $word }
                $column = $end + 1
            }
            $first = $matched | Select-Object -First 1
            $last = $matched | Select-Object -Last 1
            return @{
                Text = $match.Value
                X = [int](([int]$first.left + [int]$last.left + [int]$last.width) / 2)
                Y = [int]([int]$first.top + [int]$first.height / 2)
            }
        }
        Start-Sleep -Milliseconds 150
    } while ($timer.Elapsed.TotalSeconds -lt $Seconds)
    throw "Timed out waiting for visible text '$Pattern' in $Path"
}

function Click-DesktopText($Window, [string] $Pattern, [string] $Path) {
    $point = Wait-DesktopText $Window $Pattern $Path
    Click-DesktopPoint $Window $point.X $point.Y
}

function Click-DesktopPoint($Window, [int] $X, [int] $Y) {
    if ($IsWindows) {
        $null = [DesktopInput]::SetForegroundWindow($Window)
        $previous = [DesktopInput]::SetThreadDpiAwarenessContext([IntPtr](-4))
        try {
            $bounds = [DesktopInput]::ClientBounds($Window)
            [DesktopInput]::Click(($bounds.Left + $X), ($bounds.Top + $Y))
        } finally { $null = [DesktopInput]::SetThreadDpiAwarenessContext($previous) }
    } else {
        xdotool windowfocus $Window mousemove --window $Window $X $Y click 1 mousemove 0 0
    }
}

function Click-DesktopPrimary($Window, [string] $Path) {
    if ($IsWindows) {
        $magick = (Get-Command magick -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1).Source
        if (!$magick) {
            $magick = (Get-Item "$env:ProgramFiles/ImageMagick-*/magick.exe" | Select-Object -First 1).FullName
        }
        if (!$magick) { throw "ImageMagick is required for desktop acceptance" }
    } else { $magick = "convert" }
    # Sparse OCR misses dark text in the orange button on a dark canvas.
    # Match its fill bounds and require exactly one possible button.
    Save-DesktopImage $Window $Path
    $components = & $magick $Path -alpha off -fuzz '6%' -fill black -opaque '#E57539' +fuzz -fill white '+opaque' black `
        -define connected-components:verbose=true -connected-components 4 null:
    $buttons = @(foreach ($component in $components) {
        if ($component -match '^\s*\d+:\s+(\d+)x(\d+)\+(\d+)\+(\d+)\s+.*(?:srgb\(0,0,0\)|gray\(0\))$' -and
            [int]$Matches[1] -gt 45 -and [int]$Matches[2] -gt 14) {
            @{ X = [int]$Matches[3] + [int]$Matches[1] / 2; Y = [int]$Matches[4] + [int]$Matches[2] / 2 }
        }
    })
    if ($buttons.Count -ne 1) { throw "Expected one primary button in $Path" }
    Click-DesktopPoint $Window $buttons[0].X $buttons[0].Y
}
