# Generates original MIT/Apache-2.0 multi-resolution Windows .ico files for
# StAnish View (app icon + Plan A Dark Studio Split per-extension icons).
# Typography: Outfit 500 Medium (SIL OFL 1.1) from scripts/fonts/Outfit-Medium.ttf
# (or installed system Outfit font), with graceful fallback to Segoe UI Semibold.
# Uses built-in Windows .NET System.Drawing — zero external tools required.

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing

$outDir = Join-Path $PSScriptRoot "..\crates\viewer-app\assets\icons"
$fontDir = Join-Path $PSScriptRoot "fonts"
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
New-Item -ItemType Directory -Force -Path $fontDir | Out-Null

$pfc = [System.Drawing.Text.PrivateFontCollection]::new()
$script:UseOutfit = $false
$script:OutfitFamily = $null
$script:FontLabel = "Segoe UI Semibold (fallback)"

$outfitTtf = Join-Path $fontDir "Outfit-Medium.ttf"
if (Test-Path $outfitTtf) {
    try {
        $pfc.AddFontFile($outfitTtf)
        if ($pfc.Families.Count -gt 0) {
            $script:OutfitFamily = $pfc.Families[0]
            $script:UseOutfit = $true
            $script:FontLabel = "Outfit 500 Medium (scripts/fonts/Outfit-Medium.ttf)"
        }
    } catch {
        Write-Warning "Failed to load Outfit-Medium.ttf; falling back to system font"
    }
}

if (-not $script:UseOutfit) {
    $installed = [System.Drawing.Text.InstalledFontCollection]::new()
    foreach ($fam in $installed.Families) {
        if ($fam.Name -eq "Outfit Medium" -or $fam.Name -eq "Outfit") {
            $script:OutfitFamily = $fam
            $script:UseOutfit = $true
            $script:FontLabel = "$($fam.Name) (system installed)"
            break
        }
    }
}

$sizes = @(16, 24, 32, 48, 64, 256)

function New-RoundedRectPath {
    param([float]$x, [float]$y, [float]$w, [float]$h, [float]$r)
    $path = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $d = [float]($r * 2.0)
    if ($d -gt $w) { $d = $w }
    if ($d -gt $h) { $d = $h }
    $path.AddArc([float]$x, [float]$y, [float]$d, [float]$d, [float]180, [float]90)
    $path.AddArc([float]($x + $w - $d), [float]$y, [float]$d, [float]$d, [float]270, [float]90)
    $path.AddArc([float]($x + $w - $d), [float]($y + $h - $d), [float]$d, [float]$d, [float]0, [float]90)
    $path.AddArc([float]$x, [float]($y + $h - $d), [float]$d, [float]$d, [float]90, [float]90)
    $path.CloseFigure()
    return $path
}

function New-IconFont {
    param([float]$fontSize)
    if ($script:UseOutfit -and $null -ne $script:OutfitFamily) {
        # Static Medium TTF renders true 500 weight with FontStyle::Regular.
        return [System.Drawing.Font]::new($script:OutfitFamily, $fontSize, [System.Drawing.FontStyle]::Regular, [System.Drawing.GraphicsUnit]::Pixel)
    }
    return [System.Drawing.Font]::new("Segoe UI Semibold", $fontSize, [System.Drawing.FontStyle]::Regular, [System.Drawing.GraphicsUnit]::Pixel)
}

function Write-IcoFromPngBuffers {
    param([string]$Path, [int[]]$IconSizes, [System.Collections.Generic.List[byte[]]]$PngList)
    $ms = [System.IO.MemoryStream]::new()
    $bw = [System.IO.BinaryWriter]::new($ms)
    # ICONDIR header
    $bw.Write([uint16]0)
    $bw.Write([uint16]1)
    $bw.Write([uint16]$IconSizes.Count)
    $offset = 6 + (16 * $IconSizes.Count)
    for ($i = 0; $i -lt $IconSizes.Count; $i++) {
        $sz = $IconSizes[$i]
        $b = if ($sz -ge 256) { [byte]0 } else { [byte]$sz }
        $png = $PngList[$i]
        $bw.Write($b)
        $bw.Write($b)
        $bw.Write([byte]0)
        $bw.Write([byte]0)
        $bw.Write([uint16]1)
        $bw.Write([uint16]32)
        $bw.Write([uint32]$png.Length)
        $bw.Write([uint32]$offset)
        $offset += $png.Length
    }
    foreach ($png in $PngList) {
        $bw.Write($png)
    }
    $bw.Flush()
    [System.IO.File]::WriteAllBytes($Path, $ms.ToArray())
    $bw.Dispose()
    $ms.Dispose()
}

function Render-AppIcon {
    param([int]$size)
    $bmp = [System.Drawing.Bitmap]::new($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.Clear([System.Drawing.Color]::Transparent)

    $pad = [float]($size * 0.05)
    $w = [float]($size - $pad * 2)
    $r = [float]($size * 0.22)

    $bgPath = New-RoundedRectPath $pad $pad $w $w $r
    $bgBrush = [System.Drawing.Drawing2D.LinearGradientBrush]::new(
        [System.Drawing.PointF]::new($pad, $pad),
        [System.Drawing.PointF]::new($pad, [float]($pad + $w)),
        [System.Drawing.Color]::FromArgb(255, 28, 30, 38),
        [System.Drawing.Color]::FromArgb(255, 13, 14, 18)
    )
    $g.FillPath($bgBrush, $bgPath)

    $borderPen = [System.Drawing.Pen]::new([System.Drawing.Color]::FromArgb(255, 62, 66, 82), [float][Math]::Max(1.0, $size * 0.035))
    $g.DrawPath($borderPen, $bgPath)

    # Stylized studio viewfinder + play/frame accent
    $accent = [System.Drawing.Color]::FromArgb(255, 79, 140, 255)
    $accentPen = [System.Drawing.Pen]::new($accent, [float][Math]::Max(1.5, $size * 0.075))
    $accentPen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
    $accentPen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
    $accentPen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round

    $inner = [float]($size * 0.26)
    $iw = [float]($size - $inner * 2)
    $innerPath = New-RoundedRectPath $inner $inner $iw $iw ([float]($size * 0.10))
    $g.DrawPath($accentPen, $innerPath)

    # Center triangle (media play glyph)
    $cx = [float]($size * 0.52)
    $cy = [float]($size * 0.50)
    $triR = [float]($size * 0.145)
    $pts = [System.Drawing.PointF[]]@(
        [System.Drawing.PointF]::new([float]($cx - $triR * 0.75), [float]($cy - $triR * 0.90)),
        [System.Drawing.PointF]::new([float]($cx + $triR * 1.05), $cy),
        [System.Drawing.PointF]::new([float]($cx - $triR * 0.75), [float]($cy + $triR * 0.90))
    )
    $whiteBrush = [System.Drawing.SolidBrush]::new([System.Drawing.Color]::FromArgb(255, 244, 244, 248))
    $g.FillPolygon($whiteBrush, $pts)

    $ms = [System.IO.MemoryStream]::new()
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $bytes = $ms.ToArray()

    $ms.Dispose(); $whiteBrush.Dispose(); $innerPath.Dispose(); $accentPen.Dispose()
    $borderPen.Dispose(); $bgBrush.Dispose(); $bgPath.Dispose(); $g.Dispose(); $bmp.Dispose()
    return , $bytes
}

function Render-FileIcon {
    param(
        [int]$size,
        [string]$label,
        [string]$bgHex,
        [string]$softHex,
        [string]$fgHex,
        [string]$kind
    )
    $bmp = [System.Drawing.Bitmap]::new($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::AntiAliasGridFit
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)

    $u = [float]($size / 64.0)
    $bgColor = [System.Drawing.ColorTranslator]::FromHtml($bgHex)
    $softColor = [System.Drawing.ColorTranslator]::FromHtml($softHex)
    $fgColor = [System.Drawing.ColorTranslator]::FromHtml($fgHex)

    $bgBrush = [System.Drawing.SolidBrush]::new($bgColor)
    $softBrush = [System.Drawing.SolidBrush]::new($softColor)
    $textBrush = [System.Drawing.SolidBrush]::new($fgColor)

    $sf = [System.Drawing.StringFormat]::new([System.Drawing.StringFormat]::GenericTypographic)
    $sf.Alignment = [System.Drawing.StringAlignment]::Center
    $sf.LineAlignment = [System.Drawing.StringAlignment]::Center
    $sf.FormatFlags = [System.Drawing.StringFormatFlags]::NoWrap

    if ($size -le 16) {
        # Plan A adaptive 16px compact design: dark square + colored border + centered pill + crisp Outfit text
        $cardPath = New-RoundedRectPath ([float](3.0 * $u)) ([float](3.0 * $u)) ([float](58.0 * $u)) ([float](58.0 * $u)) ([float](12.0 * $u))
        $darkBrush = [System.Drawing.SolidBrush]::new([System.Drawing.Color]::FromArgb(255, 24, 26, 34))
        $g.FillPath($darkBrush, $cardPath)
        $borderPen = [System.Drawing.Pen]::new($softColor, [float]([Math]::Max(1.0, 4.0 * $u)))
        $g.DrawPath($borderPen, $cardPath)

        $pillX = [float](7.0 * $u)
        $pillY = [float](14.0 * $u)
        $pillW = [float](50.0 * $u)
        $pillH = [float](36.0 * $u)
        $pillPath = New-RoundedRectPath $pillX $pillY $pillW $pillH ([float](7.0 * $u))
        $g.FillPath($bgBrush, $pillPath)

        $rawFs = if ($label.Length -ge 4) { [float](19.2 * $u) } else { [float](24.0 * $u) }
        $font = New-IconFont ([float][Math]::Max(5.2, $rawFs))
        $maxW = [float]($pillW * 0.90)
        $measured = $g.MeasureString($label, $font, [System.Drawing.PointF]::Empty, $sf)
        if ($measured.Width -gt $maxW -and $measured.Width -gt 0.1) {
            $adj = [float]($font.Size * ($maxW / $measured.Width))
            $font.Dispose()
            $font = New-IconFont $adj
        }
        $textRect = [System.Drawing.RectangleF]::new($pillX, [float]($pillY + 0.5 * $u), $pillW, $pillH)
        $g.DrawString($label, $font, $textBrush, $textRect, $sf)

        $font.Dispose(); $pillPath.Dispose(); $borderPen.Dispose(); $darkBrush.Dispose(); $cardPath.Dispose()
    } else {
        # Plan A full Dark Studio Split (>= 24px): dark card + top accent strip + category glyph + wide Outfit pill
        $cardX = [float](6.0 * $u)
        $cardY = [float](3.0 * $u)
        $cardW = [float](52.0 * $u)
        $cardH = [float](58.0 * $u)
        $cardPath = New-RoundedRectPath $cardX $cardY $cardW $cardH ([float](9.0 * $u))
        $cardBrush = [System.Drawing.Drawing2D.LinearGradientBrush]::new(
            [System.Drawing.PointF]::new($cardX, $cardY),
            [System.Drawing.PointF]::new($cardX, [float]($cardY + $cardH)),
            [System.Drawing.Color]::FromArgb(255, 34, 37, 48),
            [System.Drawing.Color]::FromArgb(255, 19, 21, 27)
        )
        $g.FillPath($cardBrush, $cardPath)
        $borderPen = [System.Drawing.Pen]::new([System.Drawing.Color]::FromArgb(255, 60, 66, 84), [float]([Math]::Max(1.0, 1.8 * $u)))
        $g.DrawPath($borderPen, $cardPath)

        # Top slim accent strip
        $stripPath = New-RoundedRectPath ([float](13.0 * $u)) ([float](7.5 * $u)) ([float](38.0 * $u)) ([float](3.2 * $u)) ([float](1.6 * $u))
        $g.FillPath($softBrush, $stripPath)

        # Category glyph in upper half (image frame / PSD stacked layers / video play triangle)
        $glyphPen = [System.Drawing.Pen]::new([System.Drawing.Color]::FromArgb(200, 220, 226, 240), [float]([Math]::Max(1.0, 1.75 * $u)))
        $glyphPen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round
        $glyphPen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
        $glyphPen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
        $cx = [float](32.0 * $u)
        $cy = [float](23.2 * $u)

        if ($kind -eq "video") {
            $r = [float](6.4 * $u)
            $pts = [System.Drawing.PointF[]]@(
                [System.Drawing.PointF]::new([float]($cx - $r * 0.58), [float]($cy - $r * 0.82)),
                [System.Drawing.PointF]::new([float]($cx + $r * 0.95), $cy),
                [System.Drawing.PointF]::new([float]($cx - $r * 0.58), [float]($cy + $r * 0.82))
            )
            $g.DrawPolygon($glyphPen, $pts)
        } elseif ($kind -eq "psd") {
            $lw = [float](11.0 * $u)
            $lh = [float](3.2 * $u)
            $dy = [float](3.9 * $u)
            for ($k = -1; $k -le 1; $k++) {
                $ly = [float]($cy + $k * $dy)
                $pts = [System.Drawing.PointF[]]@(
                    [System.Drawing.PointF]::new($cx, [float]($ly - $lh)),
                    [System.Drawing.PointF]::new([float]($cx + $lw), $ly),
                    [System.Drawing.PointF]::new($cx, [float]($ly + $lh)),
                    [System.Drawing.PointF]::new([float]($cx - $lw), $ly)
                )
                $g.DrawPolygon($glyphPen, $pts)
            }
        } else {
            $bw = [float](18.8 * $u)
            $bh = [float](12.8 * $u)
            $x0 = [float]($cx - $bw * 0.5)
            $y0 = [float]($cy - $bh * 0.5)
            $framePath = New-RoundedRectPath $x0 $y0 $bw $bh ([float](2.0 * $u))
            $g.DrawPath($glyphPen, $framePath)
            $sunBrush = [System.Drawing.SolidBrush]::new([System.Drawing.Color]::FromArgb(200, 220, 226, 240))
            $sunR = [float]([Math]::Max(1.0, 1.35 * $u))
            $g.FillEllipse($sunBrush, [float]($x0 + $bw * 0.28 - $sunR), [float]($y0 + $bh * 0.33 - $sunR), [float]($sunR * 2.0), [float]($sunR * 2.0))
            $mtnPts = [System.Drawing.PointF[]]@(
                [System.Drawing.PointF]::new([float]($x0 + $bw * 0.14), [float]($y0 + $bh * 0.85)),
                [System.Drawing.PointF]::new([float]($x0 + $bw * 0.42), [float]($y0 + $bh * 0.46)),
                [System.Drawing.PointF]::new([float]($x0 + $bw * 0.60), [float]($y0 + $bh * 0.66)),
                [System.Drawing.PointF]::new([float]($x0 + $bw * 0.76), [float]($y0 + $bh * 0.40)),
                [System.Drawing.PointF]::new([float]($x0 + $bw * 0.90), [float]($y0 + $bh * 0.85))
            )
            $g.DrawLines($glyphPen, $mtnPts)
            $sunBrush.Dispose(); $framePath.Dispose()
        }

        # Bottom wide color pill
        $pillX = [float](8.5 * $u)
        $pillY = [float](35.5 * $u)
        $pillW = [float](47.0 * $u)
        $pillH = [float](23.0 * $u)
        $pillPath = New-RoundedRectPath $pillX $pillY $pillW $pillH ([float](6.5 * $u))
        $g.FillPath($bgBrush, $pillPath)

        # Crisp Outfit 500 Medium typography, tightly fitted without loose gaps
        $rawFs = if ($label.Length -ge 4) { [float](15.0 * $u) } else { [float](18.2 * $u) }
        $font = New-IconFont ([float][Math]::Max(6.0, $rawFs))
        $maxW = [float]($pillW * 0.86)
        $measured = $g.MeasureString($label, $font, [System.Drawing.PointF]::Empty, $sf)
        if ($measured.Width -gt $maxW -and $measured.Width -gt 0.1) {
            $adj = [float]($font.Size * ($maxW / $measured.Width))
            $font.Dispose()
            $font = New-IconFont $adj
        }
        $textRect = [System.Drawing.RectangleF]::new($pillX, [float]($pillY + 0.6 * $u), $pillW, $pillH)
        $g.DrawString($label, $font, $textBrush, $textRect, $sf)

        $font.Dispose(); $pillPath.Dispose(); $glyphPen.Dispose()
        $stripPath.Dispose(); $borderPen.Dispose(); $cardBrush.Dispose(); $cardPath.Dispose()
    }

    $ms = [System.IO.MemoryStream]::new()
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $bytes = $ms.ToArray()

    $ms.Dispose(); $sf.Dispose(); $textBrush.Dispose(); $softBrush.Dispose(); $bgBrush.Dispose()
    $g.Dispose(); $bmp.Dispose()
    return , $bytes
}

# 1. App main icon
$appPngs = [System.Collections.Generic.List[byte[]]]::new()
foreach ($s in $sizes) { $appPngs.Add((Render-AppIcon $s)) }
Write-IcoFromPngBuffers (Join-Path $outDir "app.ico") $sizes $appPngs

# 2. Per-extension file-type icons (matching icons.rc resource IDs 101..113)
#    Plan A + Outfit 500 Medium + custom zero-collision studio palette.
$specs = @(
    @{ File = "ext_png.ico";  Label = "PNG";  Bg = "#DC2626"; Soft = "#F87171"; Fg = "#FFFFFF"; Kind = "image" },
    @{ File = "ext_jpg.ico";  Label = "JPG";  Bg = "#0891B2"; Soft = "#22D3EE"; Fg = "#FFFFFF"; Kind = "image" },
    @{ File = "ext_webp.ico"; Label = "WEBP"; Bg = "#0D9488"; Soft = "#2DD4BF"; Fg = "#FFFFFF"; Kind = "image" },
    @{ File = "ext_gif.ico";  Label = "GIF";  Bg = "#16A34A"; Soft = "#4ADE80"; Fg = "#FFFFFF"; Kind = "image" },
    @{ File = "ext_bmp.ico";  Label = "BMP";  Bg = "#EA580C"; Soft = "#FB923C"; Fg = "#FFFFFF"; Kind = "image" },
    @{ File = "ext_tga.ico";  Label = "TGA";  Bg = "#CA8A04"; Soft = "#FACC15"; Fg = "#FFFFFF"; Kind = "image" },
    @{ File = "ext_tif.ico";  Label = "TIF";  Bg = "#7C3AED"; Soft = "#A78BFA"; Fg = "#FFFFFF"; Kind = "image" },
    @{ File = "ext_psd.ico";  Label = "PSD";  Bg = "#1D4ED8"; Soft = "#60A5FA"; Fg = "#FFFFFF"; Kind = "psd"   },
    @{ File = "ext_mp4.ico";  Label = "MP4";  Bg = "#A21CAF"; Soft = "#E879F9"; Fg = "#FFFFFF"; Kind = "video" },
    @{ File = "ext_mov.ico";  Label = "MOV";  Bg = "#0284C7"; Soft = "#38BDF8"; Fg = "#FFFFFF"; Kind = "video" },
    @{ File = "ext_mkv.ico";  Label = "MKV";  Bg = "#334155"; Soft = "#FACC15"; Fg = "#FDE047"; Kind = "video" },
    @{ File = "ext_webm.ico"; Label = "WEBM"; Bg = "#65A30D"; Soft = "#A3E635"; Fg = "#FFFFFF"; Kind = "video" },
    @{ File = "ext_avi.ico";  Label = "AVI";  Bg = "#92400E"; Soft = "#F59E0B"; Fg = "#FFFFFF"; Kind = "video" }
)

foreach ($spec in $specs) {
    $pngs = [System.Collections.Generic.List[byte[]]]::new()
    foreach ($s in $sizes) {
        $pngs.Add((Render-FileIcon $s $spec.Label $spec.Bg $spec.Soft $spec.Fg $spec.Kind))
    }
    Write-IcoFromPngBuffers (Join-Path $outDir $spec.File) $sizes $pngs
}

$pfc.Dispose()
Write-Host "Generated $($specs.Count + 1) Plan-A icons using $($script:FontLabel) in $outDir"
if (-not $script:UseOutfit) {
    Write-Host "Tip: Place Outfit-Medium.ttf (SIL OFL 1.1) in scripts\fonts\Outfit-Medium.ttf and re-run for exact Outfit 500 Medium typography."
}
