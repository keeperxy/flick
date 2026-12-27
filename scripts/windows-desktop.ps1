function Write-Tree($Element, [int] $Depth = 0) {
    $walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker
    $current = $Element.Current
    $focused = if ($current.HasKeyboardFocus) { ' (focused)' } else { '' }
    Write-Host ('{0}{1} {2}{3}' -f ('  ' * $Depth), $current.ControlType.ProgrammaticName, $current.Name, $focused)
    $child = $walker.GetFirstChild($Element)
    while ($null -ne $child) {
        Write-Tree $child ($Depth + 1)
        $child = $walker.GetNextSibling($child)
    }
}

function New-FlickProfile([string] $Directory, [string] $Video, [string] $Title) {
    New-Item -ItemType Directory -Path $Directory | Out-Null
    $env:FLICK_SETTINGS_PATH = Join-Path $Directory 'settings.json'
    $env:FLICK_DATA_DIR = Join-Path $Directory 'data'
    $env:FLICK_DOWNLOAD_DIR = Join-Path $Directory 'downloads'
    $env:FLICK_LOCAL_TRANSFERS = '1'
    $env:FLICK_AUDIO = 'null'
    $settings = @{
        remote = @{ setup_done = $true }
        transfers = @{ seed_completed = $true }
        appearance = @{ language = 'en' }
    }
    if ($Video) {
        $settings.library = @(@{ path = (Resolve-Path -LiteralPath $Video).Path; title = $Title })
    }
    # Windows PowerShell's UTF8 encoding adds a byte order mark.
    [System.IO.File]::WriteAllText($env:FLICK_SETTINGS_PATH, ($settings | ConvertTo-Json -Depth 5))
}
