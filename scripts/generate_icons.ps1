# Generates original MIT/Apache-2.0 multi-resolution Windows .ico files for
# StAnish View (P-1 Diagonal Viewfinder x Ribbon S x Focus Dot app icon + Plan A Dark Studio Split per-extension icons).
# Typography: Bahnschrift Bold (DIN geometric sans-serif built into Windows 10/11),
# with graceful fallback to Segoe UI Bold.
# Uses built-in Windows .NET System.Drawing — zero external tools required.

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing

$outDir = Join-Path $PSScriptRoot "..\crates\viewer-app\assets\icons"
New-Item -ItemType Directory -Force -Path $outDir | Out-Null

$script:IconFontName = "Segoe UI"
$script:FontLabel = "Segoe UI Bold (fallback)"
$installed = [System.Drawing.Text.InstalledFontCollection]::new()
foreach ($fam in $installed.Families) {
    if ($fam.Name -eq "Bahnschrift") {
        $script:IconFontName = "Bahnschrift"
        $script:FontLabel = "Bahnschrift Bold (Windows DIN geometric)"
        break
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

function Draw-CenteredBadgeText {
    param(
        [System.Drawing.Graphics]$g,
        [string]$label,
        [float]$rawEmSize,
        [float]$pillX,
        [float]$pillY,
        [float]$pillW,
        [float]$pillH,
        [float]$widthRatio,
        [float]$heightRatio,
        [System.Drawing.Brush]$brush
    )
    $ff = [System.Drawing.FontFamily]::new($script:IconFontName)
    $sfPath = [System.Drawing.StringFormat]::new([System.Drawing.StringFormat]::GenericTypographic)
    $sfPath.FormatFlags = [System.Drawing.StringFormatFlags]::NoWrap

    $em = $rawEmSize
    $gp = [System.Drawing.Drawing2D.GraphicsPath]::new([System.Drawing.Drawing2D.FillMode]::Winding)
    $gp.AddString($label, $ff, [int][System.Drawing.FontStyle]::Bold, $em, [System.Drawing.PointF]::Empty, $sfPath)
    $bounds = $gp.GetBounds()

    $maxW = [float]($pillW * $widthRatio)
    $maxH = [float]($pillH * $heightRatio)
    $scale = [float]1.0
    if ($bounds.Width -gt $maxW -and $bounds.Width -gt 0.1) {
        $scale = [Math]::Min($scale, [float]($maxW / $bounds.Width))
    }
    if ($bounds.Height -gt $maxH -and $bounds.Height -gt 0.1) {
        $scale = [Math]::Min($scale, [float]($maxH / $bounds.Height))
    }
    if ($scale -lt 0.999) {
        $gp.Dispose()
        $em = [float]($em * $scale)
        $gp = [System.Drawing.Drawing2D.GraphicsPath]::new([System.Drawing.Drawing2D.FillMode]::Winding)
        $gp.AddString($label, $ff, [int][System.Drawing.FontStyle]::Bold, $em, [System.Drawing.PointF]::Empty, $sfPath)
        $bounds = $gp.GetBounds()
    }

    # Center by actual glyph ink bounds (eliminates GDI+ DrawString descender upward bias)
    $dx = [float](($pillX + $pillW * 0.5) - ($bounds.X + $bounds.Width * 0.5))
    $dy = [float](($pillY + $pillH * 0.5) - ($bounds.Y + $bounds.Height * 0.5))
    $mat = [System.Drawing.Drawing2D.Matrix]::new()
    $mat.Translate($dx, $dy)
    $gp.Transform($mat)
    $g.FillPath($brush, $gp)

    $mat.Dispose(); $gp.Dispose(); $sfPath.Dispose(); $ff.Dispose()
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
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)

    # P-1: Diagonal Viewfinder x Clean Ribbon S x Focus Dot (256-unit coordinate system)
    $u = [float]($size / 256.0)

    # Clean CSP-inspired light card background (#FFFFFF -> #E7EEF7)
    $bgPath = New-RoundedRectPath ([float](12.0 * $u)) ([float](12.0 * $u)) ([float](232.0 * $u)) ([float](232.0 * $u)) ([float](54.0 * $u))
    $bgBrush = [System.Drawing.Drawing2D.LinearGradientBrush]::new(
        [System.Drawing.PointF]::new([float](12.0 * $u), [float](12.0 * $u)),
        [System.Drawing.PointF]::new([float](12.0 * $u), [float](244.0 * $u)),
        [System.Drawing.Color]::FromArgb(255, 255, 255, 255),
        [System.Drawing.Color]::FromArgb(255, 231, 238, 247)
    )
    $g.FillPath($bgBrush, $bgPath)

    $borderPen = [System.Drawing.Pen]::new([System.Drawing.Color]::FromArgb(255, 203, 213, 225), [float]([Math]::Max(1.0, 6.0 * $u)))
    $g.DrawPath($borderPen, $bgPath)

    # Diagonal bold viewfinder brackets (top-left & bottom-right, #1E2636)
    $bracketW = [float]([Math]::Max(1.2, 15.0 * $u))
    $bracketPen = [System.Drawing.Pen]::new([System.Drawing.Color]::FromArgb(255, 30, 38, 54), $bracketW)
    $bracketPen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
    $bracketPen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
    $bracketPen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round

    $tlBracket = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $tlBracket.AddLine([float](40.0 * $u), [float](84.0 * $u), [float](40.0 * $u), [float](52.0 * $u))
    $tlBracket.AddArc([float](40.0 * $u), [float](40.0 * $u), [float](24.0 * $u), [float](24.0 * $u), [float]180, [float]90)
    $tlBracket.AddLine([float](52.0 * $u), [float](40.0 * $u), [float](84.0 * $u), [float](40.0 * $u))
    $g.DrawPath($bracketPen, $tlBracket)

    $brBracket = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $brBracket.AddLine([float](216.0 * $u), [float](172.0 * $u), [float](216.0 * $u), [float](204.0 * $u))
    $brBracket.AddArc([float](192.0 * $u), [float](192.0 * $u), [float](24.0 * $u), [float](24.0 * $u), [float]0, [float]90)
    $brBracket.AddLine([float](204.0 * $u), [float](216.0 * $u), [float](172.0 * $u), [float](216.0 * $u))
    $g.DrawPath($bracketPen, $brBracket)

    # Top-right catchy focus dot (cx=204, cy=52, r=14, CSP blue gradient)
    $dotBrush = [System.Drawing.Drawing2D.LinearGradientBrush]::new(
        [System.Drawing.PointF]::new([float](190.0 * $u), [float](38.0 * $u)),
        [System.Drawing.PointF]::new([float](218.0 * $u), [float](66.0 * $u)),
        [System.Drawing.Color]::FromArgb(255, 56, 189, 248),
        [System.Drawing.Color]::FromArgb(255, 21, 101, 216)
    )
    $g.FillEllipse($dotBrush, [float](190.0 * $u), [float](38.0 * $u), [float](28.0 * $u), [float](28.0 * $u))

    # Centered Clean Ribbon S (scaled 0.82 around center 128,128)
    $gState = $g.Save()
    $g.TranslateTransform([float](128.0 * $u), [float](128.0 * $u))
    $g.ScaleTransform([float]0.82, [float]0.82)
    $g.TranslateTransform([float](-128.0 * $u), [float](-128.0 * $u))

    $strokeW = [float]([Math]::Max(2.2, 30.0 * $u))
    $upperPath = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $upperPath.AddLine([float](190.0 * $u), [float](66.0 * $u), [float](104.0 * $u), [float](66.0 * $u))
    $upperPath.AddBezier(
        [float](104.0 * $u), [float](66.0 * $u),
        [float](75.0 * $u),  [float](66.0 * $u),
        [float](58.0 * $u),  [float](82.0 * $u),
        [float](58.0 * $u),  [float](104.0 * $u)
    )
    $upperPath.AddBezier(
        [float](58.0 * $u),  [float](104.0 * $u),
        [float](58.0 * $u),  [float](126.0 * $u),
        [float](75.0 * $u),  [float](138.0 * $u),
        [float](104.0 * $u), [float](138.0 * $u)
    )
    $upperPath.AddLine([float](104.0 * $u), [float](138.0 * $u), [float](148.0 * $u), [float](138.0 * $u))

    $slatePen = [System.Drawing.Pen]::new([System.Drawing.Color]::FromArgb(255, 30, 38, 54), $strokeW)
    $slatePen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
    $slatePen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
    $slatePen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round
    $g.DrawPath($slatePen, $upperPath)

    # Lower S ribbon (CSP sky-to-cobalt blue gradient #38BDF8 -> #1565D8)
    $lowerPath = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $lowerPath.AddLine([float](66.0 * $u), [float](190.0 * $u), [float](152.0 * $u), [float](190.0 * $u))
    $lowerPath.AddBezier(
        [float](152.0 * $u), [float](190.0 * $u),
        [float](181.0 * $u), [float](190.0 * $u),
        [float](198.0 * $u), [float](174.0 * $u),
        [float](198.0 * $u), [float](152.0 * $u)
    )
    $lowerPath.AddBezier(
        [float](198.0 * $u), [float](152.0 * $u),
        [float](198.0 * $u), [float](130.0 * $u),
        [float](181.0 * $u), [float](118.0 * $u),
        [float](152.0 * $u), [float](118.0 * $u)
    )
    $lowerPath.AddLine([float](152.0 * $u), [float](118.0 * $u), [float](108.0 * $u), [float](118.0 * $u))

    $blueBrush = [System.Drawing.Drawing2D.LinearGradientBrush]::new(
        [System.Drawing.PointF]::new([float](66.0 * $u), [float](118.0 * $u)),
        [System.Drawing.PointF]::new([float](198.0 * $u), [float](190.0 * $u)),
        [System.Drawing.Color]::FromArgb(255, 56, 189, 248),
        [System.Drawing.Color]::FromArgb(255, 21, 101, 216)
    )
    $bluePen = [System.Drawing.Pen]::new($blueBrush, $strokeW)
    $bluePen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
    $bluePen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
    $bluePen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round
    $g.DrawPath($bluePen, $lowerPath)

    # Center white play notch
    $pts = [System.Drawing.PointF[]]@(
        [System.Drawing.PointF]::new([float](117.0 * $u), [float](112.0 * $u)),
        [System.Drawing.PointF]::new([float](149.0 * $u), [float](128.0 * $u)),
        [System.Drawing.PointF]::new([float](117.0 * $u), [float](144.0 * $u))
    )
    $whiteBrush = [System.Drawing.SolidBrush]::new([System.Drawing.Color]::FromArgb(255, 255, 255, 255))
    $g.FillPolygon($whiteBrush, $pts)

    $g.Restore($gState)

    $ms = [System.IO.MemoryStream]::new()
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $bytes = $ms.ToArray()

    $ms.Dispose(); $whiteBrush.Dispose(); $bluePen.Dispose(); $blueBrush.Dispose(); $lowerPath.Dispose()
    $slatePen.Dispose(); $upperPath.Dispose(); $dotBrush.Dispose(); $brBracket.Dispose(); $tlBracket.Dispose()
    $bracketPen.Dispose(); $borderPen.Dispose(); $bgBrush.Dispose(); $bgPath.Dispose(); $g.Dispose(); $bmp.Dispose()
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

    if ($size -le 16) {
        # 16px compact Details view (Style 3): full-width bold color band for maximum 1080p/1440p legibility
        $cardPath = New-RoundedRectPath ([float](2.5 * $u)) ([float](2.5 * $u)) ([float](59.0 * $u)) ([float](59.0 * $u)) ([float](11.0 * $u))
        $darkBrush = [System.Drawing.SolidBrush]::new([System.Drawing.Color]::FromArgb(255, 24, 26, 34))
        $g.FillPath($darkBrush, $cardPath)
        $borderPen = [System.Drawing.Pen]::new($softColor, [float]([Math]::Max(1.0, 4.2 * $u)))
        $g.DrawPath($borderPen, $cardPath)

        $pillX = [float](3.0 * $u)
        $pillY = [float](12.0 * $u)
        $pillW = [float](58.0 * $u)
        $pillH = [float](40.0 * $u)
        $pillPath = New-RoundedRectPath $pillX $pillY $pillW $pillH ([float](6.0 * $u))
        $g.FillPath($bgBrush, $pillPath)

        $rawFs = if ($label.Length -ge 4) { [float](22.5 * $u) } else { [float](27.0 * $u) }
        Draw-CenteredBadgeText $g $label ([float][Math]::Max(5.8, $rawFs)) $pillX $pillY $pillW $pillH ([float]0.90) ([float]0.76) $textBrush

        $pillPath.Dispose(); $borderPen.Dispose(); $darkBrush.Dispose(); $cardPath.Dispose()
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

        # Bottom wide color pill (Style 1: wider 51u pill + crisp Bahnschrift Bold)
        $pillX = [float](6.5 * $u)
        $pillY = [float](34.0 * $u)
        $pillW = [float](51.0 * $u)
        $pillH = [float](25.0 * $u)
        $pillPath = New-RoundedRectPath $pillX $pillY $pillW $pillH ([float](6.5 * $u))
        $g.FillPath($bgBrush, $pillPath)

        # Crisp DIN-style Bahnschrift Bold typography centered by exact glyph ink bounds
        $rawFs = if ($label.Length -ge 4) { [float](18.2 * $u) } else { [float](21.0 * $u) }
        Draw-CenteredBadgeText $g $label ([float][Math]::Max(6.5, $rawFs)) $pillX $pillY $pillW $pillH ([float]0.88) ([float]0.72) $textBrush

        $pillPath.Dispose(); $glyphPen.Dispose()
        $stripPath.Dispose(); $borderPen.Dispose(); $cardBrush.Dispose(); $cardPath.Dispose()
    }

    $ms = [System.IO.MemoryStream]::new()
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $bytes = $ms.ToArray()

    $ms.Dispose(); $textBrush.Dispose(); $softBrush.Dispose(); $bgBrush.Dispose()
    $g.Dispose(); $bmp.Dispose()
    return , $bytes
}

# 1. App main icon
$appPngs = [System.Collections.Generic.List[byte[]]]::new()
foreach ($s in $sizes) { $appPngs.Add((Render-AppIcon $s)) }
Write-IcoFromPngBuffers (Join-Path $outDir "app.ico") $sizes $appPngs

# 2. Per-extension file-type icons (matching icons.rc resource IDs 101..114)
#    Plan A + Bahnschrift Bold (Style 1 for >=24px, Style 3 full-band for 16px) + zero-collision studio palette.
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
    @{ File = "ext_avi.ico";  Label = "AVI";  Bg = "#92400E"; Soft = "#F59E0B"; Fg = "#FFFFFF"; Kind = "video" },
    @{ File = "ext_clip.ico"; Label = "CLIP"; Bg = "#E2E8F0"; Soft = "#38BDF8"; Fg = "#0F172A"; Kind = "psd"   }
)

foreach ($spec in $specs) {
    $pngs = [System.Collections.Generic.List[byte[]]]::new()
    foreach ($s in $sizes) {
        $pngs.Add((Render-FileIcon $s $spec.Label $spec.Bg $spec.Soft $spec.Fg $spec.Kind))
    }
    Write-IcoFromPngBuffers (Join-Path $outDir $spec.File) $sizes $pngs
}

Write-Host "Generated $($specs.Count + 1) icons (P-1 app logo + Plan-A extensions) using $($script:FontLabel) in $outDir"
