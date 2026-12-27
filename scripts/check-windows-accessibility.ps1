# Reads a packaged Flick's UI Automation tree from outside the process.
#
# Flick starts on a throwaway profile showing its library. The script prints
# the window's tree, fails unless it exposes search (the "Search library" field,
# or the "Search" toggle that opens it in a narrower toolbar) and the "Home"
# sidebar item, then selects the Settings sidebar item through UI
# Automation and waits for its Appearance section, proving actions reach Flick.
param(
    [Parameter(Mandatory = $true)]
    [string] $Executable
)

. "$PSScriptRoot/windows-desktop.ps1"

$ErrorActionPreference = 'Stop'
# A runner without a desktop can't show windows at all; say so instead of
# failing. With a desktop, a missing tree or a failed action fails the check.
if (-not [Environment]::UserInteractive -or (Get-Process -Id $PID).SessionId -eq 0) {
    Write-Host '::warning::Skipped the UI Automation check: this runner has no interactive desktop session.'
    exit 0
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$automation = [System.Windows.Automation.AutomationElement]

function Wait-ForElement([scriptblock] $Find, [string] $Description) {
    $deadline = (Get-Date).AddSeconds(30)
    do {
        if ($process.HasExited) { throw "Flick exited with status $($process.ExitCode)." }
        try {
            $element = & $Find
            if ($null -ne $element) { return $element }
        }
        catch {
            # A frame can replace elements while they are queried.
            if ($_.Exception -isnot [System.Windows.Automation.ElementNotAvailableException]) { throw }
        }
        Start-Sleep -Milliseconds 250
    } while ((Get-Date) -lt $deadline)
    throw "UI Automation did not expose $Description."
}

function Find-NamedElement($Window, [string] $Name, $ControlType = $null) {
    $condition = [System.Windows.Automation.PropertyCondition]::new($automation::NameProperty, $Name)
    if ($null -ne $ControlType) {
        $condition = [System.Windows.Automation.AndCondition]::new(
            [System.Windows.Automation.Condition[]] @(
                $condition,
                [System.Windows.Automation.PropertyCondition]::new($automation::ControlTypeProperty, $ControlType)))
    }
    $Window.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $condition)
}


$profileDir = Join-Path ([System.IO.Path]::GetTempPath()) "flick-uia-$([guid]::NewGuid())"
New-FlickProfile $profileDir

$process = $null
try {
    $process = Start-Process -FilePath (Resolve-Path -LiteralPath $Executable).Path -PassThru
    $condition = [System.Windows.Automation.AndCondition]::new(
        [System.Windows.Automation.Condition[]] @(
            [System.Windows.Automation.PropertyCondition]::new($automation::NameProperty, 'Flick'),
            [System.Windows.Automation.PropertyCondition]::new($automation::ProcessIdProperty, [int] $process.Id)))
    $window = Wait-ForElement {
        $automation::RootElement.FindFirst([System.Windows.Automation.TreeScope]::Children, $condition)
    } 'the Flick window'

    $tabItem = [System.Windows.Automation.ControlType]::TabItem
    try {
        $null = Wait-ForElement {
            $field = Find-NamedElement $window 'Search library'
            if ($null -ne $field) { $field } else { Find-NamedElement $window 'Search' }
        } 'search (the Search library field or the Search toggle)'
        $null = Wait-ForElement { Find-NamedElement $window 'Home' $tabItem } 'the Home sidebar item'
        $settings = Wait-ForElement { Find-NamedElement $window 'Settings' $tabItem } 'the Settings sidebar item'
    }
    finally {
        Write-Host 'UI Automation tree of the Flick window:'
        Write-Tree $window
    }

    # AccessKit gives tabs the SelectionItem pattern and routes Select to Click.
    $pattern = $null
    if (-not $settings.TryGetCurrentPattern(
        [System.Windows.Automation.SelectionItemPattern]::Pattern, [ref] $pattern)) {
        throw 'Settings does not expose the UI Automation SelectionItem pattern.'
    }
    ([System.Windows.Automation.SelectionItemPattern] $pattern).Select()
    $null = Wait-ForElement { Find-NamedElement $window 'Appearance' } 'the Settings Appearance section'
    Write-Host 'UI Automation opened Settings.'
}
finally {
    if ($null -ne $process -and -not $process.HasExited) {
        Stop-Process -Id $process.Id -Force
        $process.WaitForExit()
    }
    $logs = Join-Path $env:FLICK_DATA_DIR 'logs'
    if (Test-Path -LiteralPath $logs) {
        Get-ChildItem -LiteralPath $logs -File | ForEach-Object {
            Write-Host "--- $($_.Name)"
            Get-Content -LiteralPath $_.FullName -Tail 30 | Write-Host
        }
    }
    Remove-Item -LiteralPath $profileDir -Recurse -Force -ErrorAction SilentlyContinue
}
